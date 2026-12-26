use arcanet_ledger::{
    ArcParams, BuyerChunkAck, CatalogSnapshot, InventoryEntry, LedgerEngine, LegalManifest,
    UNITS_PER_ARC,
};

fn ack(id: &str, buyer: &str, chunk: &str, provider: &str, bytes: u64) -> BuyerChunkAck {
    BuyerChunkAck {
        download_id: id.into(),
        buyer: buyer.into(),
        chunk_id: chunk.into(),
        provider_id: provider.into(),
        bytes,
        buyer_signature: vec![7],
    }
}

#[test]
fn online_reward_heartbeat_events_and_persistence() {
    let params = ArcParams::testnet();
    let mut engine = LedgerEngine::new(params.clone(), 7).unwrap();
    engine.register_account("alice", false, 0);
    engine.register_account("bob", false, 0);
    engine.register_account("relay", true, 0);
    for slot in 0..=1 {
        engine.heartbeat("alice", slot);
        engine.heartbeat("bob", slot);
        engine.heartbeat("relay", slot);
    }
    assert_eq!(engine.online_eligible(1), vec!["alice", "bob", "relay"]);
    engine.faucet("alice", UNITS_PER_ARC).unwrap();
    assert!(engine.faucet("alice", UNITS_PER_ARC).is_err());
    let eligible = engine.online_eligible(1);
    let before = engine.ledger.total_balance();
    let plan = engine.run_online_reward(&eligible, 9, 300_000_000).unwrap();
    assert_eq!(plan.winners, 1);
    assert_eq!(plan.paid_units, plan.prize_per_winner_units);
    assert_eq!(engine.ledger.total_balance(), before + plan.paid_units);
    assert_eq!(engine.event_count(), 2);
    assert_ne!(engine.checkpoint_hash(), engine.genesis_hash);

    let dir = std::env::temp_dir().join(format!("arcanet-ledger-engine-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let path = dir.join("ledger/state.json");
    engine.save(&path).unwrap();
    let loaded = LedgerEngine::load(&path).unwrap().unwrap();
    assert_eq!(loaded.checkpoint_hash(), engine.checkpoint_hash());
    assert_eq!(loaded.ledger.total_balance(), engine.ledger.total_balance());
    let reset = engine.reset(8).unwrap();
    assert_ne!(reset.genesis_hash, engine.genesis_hash);
    assert_eq!(reset.ledger.minted(), 0);
    assert!(reset.accounts.is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn storage_engine_counts_only_online_whitelisted_peers() {
    let mut engine = LedgerEngine::new(ArcParams::target_3_arc(), 1).unwrap();
    engine.register_account("peer-a", false, 0);
    engine.register_account("peer-b", false, 0);
    for slot in 0..=11 {
        engine.heartbeat("peer-a", slot);
        engine.heartbeat("peer-b", slot);
    }
    let mut manifest = LegalManifest::default();
    manifest.chunks.insert("chunk-a".into(), 1_000_000_000);
    manifest
        .allowed_holders
        .insert("chunk-a".into(), vec!["peer-a".into()]);
    engine.register_manifest("manifest-1", manifest);
    engine.submit_inventory(
        "peer-a",
        vec![InventoryEntry {
            manifest_id: "manifest-1".into(),
            chunk_id: "chunk-a".into(),
            bytes: 1,
        }],
    );
    // peer-b claims a self-created/non-whitelisted chunk.
    engine.submit_inventory(
        "peer-b",
        vec![InventoryEntry {
            manifest_id: "fake".into(),
            chunk_id: "fake-chunk".into(),
            bytes: 1_000_000_000,
        }],
    );
    engine.record_storage_challenge("peer-a", 5, true);
    engine.record_storage_challenge("peer-b", 5, true);
    let weights = engine.eligible_storage_weights(11, 4);
    assert_eq!(weights, vec![("peer-a".to_string(), 1_000_000_000)]);
    let plan = engine
        .run_storage_reward(11, 4, 3, 3 * UNITS_PER_ARC as u128)
        .unwrap();
    assert!(plan.pool_units > 0);
    assert!(engine.ledger.balance("peer-a") > 0);
    assert_eq!(engine.ledger.balance("peer-b"), 0);
    assert!(engine
        .account_history("peer-a", 10)
        .iter()
        .any(|entry| entry.kind == "storage_reward" && entry.delta_units > 0));
    // Short online window excludes peer-a; failed challenge excludes it too.
    engine.record_storage_challenge("peer-a", 5, false);
    assert!(engine.eligible_storage_weights(11, 4).is_empty());
}

#[test]
fn catalog_and_non_catalog_import_flows_deduplicate_and_vest() {
    let params = ArcParams::testnet();
    let mut engine = LedgerEngine::new(params.clone(), 2).unwrap();
    engine.register_account("alice", false, 0);
    let good_md5 = "11111111111111111111111111111111";
    let unknown_md5 = "22222222222222222222222222222222";
    engine.set_catalog(CatalogSnapshot::from_md5s(1, [good_md5]));
    let books = vec![
        ("book-1".to_string(), good_md5.to_string()),
        ("book-1".to_string(), good_md5.to_string()),
        ("book-2".to_string(), unknown_md5.to_string()),
    ];
    let grant = engine
        .claim_catalog_import("batch-1", "alice", &books, 0)
        .unwrap()
        .unwrap();
    assert_eq!(grant.batch.book_count, 1);
    assert_eq!(engine.ledger.balance("alice"), 200_000);
    assert!(engine
        .claim_catalog_import("batch-2", "alice", &books, 0)
        .unwrap()
        .is_none());

    // A failed audit slashes/burns the scheduled periodic payout.
    let before_remaining = engine.import_batches["batch-1"].remaining_units;
    let out = engine.process_vesting("batch-1", 0, false).unwrap();
    assert!(out.burned_units > 0);
    assert_eq!(
        engine.import_batches["batch-1"].remaining_units + out.burned_units,
        before_remaining
    );
    assert_eq!(engine.burned_unissued_units, out.burned_units);

    engine.register_account("bob", false, 0);
    engine.register_account("carol", false, 0);
    engine.register_non_catalog_candidate("new-book", "alice");
    assert!(engine
        .record_demand_download("new-book", "bob", false, "batch-3", 0)
        .unwrap()
        .is_none());
    assert!(engine
        .record_demand_download("new-book", "bob", false, "batch-3", 0)
        .unwrap()
        .is_none());
    let unlocked = engine
        .record_demand_download("new-book", "carol", false, "batch-3", 0)
        .unwrap()
        .unwrap();
    assert_eq!(unlocked.immediate_units, 200_000);
    assert_eq!(engine.ledger.balance("alice"), 400_000);
    assert!(engine
        .claim_catalog_import(
            "batch-4",
            "bob",
            &[("new-book".into(), unknown_md5.into())],
            0
        )
        .unwrap()
        .is_none());
}

#[test]
fn account_history_tracks_every_balance_source_and_matches_balances() {
    let mut engine = LedgerEngine::new(ArcParams::testnet(), 40).unwrap();
    for peer in ["alice", "bob", "relay"] {
        engine.register_account(peer, peer == "relay", 0);
    }
    engine.faucet("alice", UNITS_PER_ARC).unwrap();
    engine.faucet("bob", UNITS_PER_ARC).unwrap();
    for slot in 0..=1 {
        engine.heartbeat("alice", slot);
        engine.heartbeat("bob", slot);
        engine.heartbeat("relay", slot);
    }
    let eligible = engine.online_eligible(1);
    let plan = engine.run_online_reward(&eligible, 9, 300_000_000).unwrap();
    let winner = eligible[plan.winner_indices[0]].clone();
    assert_eq!(plan.prize_per_winner_units, 1_875_000);
    assert!(engine.account_history(&winner, 10).iter().any(|entry| {
        entry.kind == "online_lottery" && entry.delta_units == plan.prize_per_winner_units as i64
    }));

    engine.transfer("alice", "bob", 10_000_000, 10).unwrap();
    assert_eq!(engine.account_history("alice", 1)[0].kind, "transfer_out");
    assert_eq!(
        engine.account_history("alice", 1)[0].delta_units,
        -10_000_000
    );
    assert_eq!(engine.account_history("bob", 1)[0].kind, "transfer_in");
    assert_eq!(engine.account_history("bob", 1)[0].delta_units, 9_000_000);

    engine
        .open_download("dl-hist", "bob", 1000, None, 1)
        .unwrap();
    assert_eq!(engine.account_history("bob", 1)[0].kind, "download_escrow");
    assert_eq!(
        engine.account_history("bob", 1)[0].delta_units,
        -(UNITS_PER_ARC as i64)
    );
    engine
        .submit_buyer_ack(ack("dl-hist", "bob", "c1", "alice", 100))
        .unwrap();
    engine
        .settle_download(
            "dl-hist",
            &["bob".to_string(), "alice".to_string()],
            &["relay".to_string()],
            7,
        )
        .unwrap();
    assert!(engine
        .account_history("alice", 20)
        .iter()
        .any(|entry| { entry.kind == "download_provider" && entry.delta_units == 50_000_000 }));
    assert!(engine
        .account_history("alice", 20)
        .iter()
        .any(|entry| { entry.kind == "download_random_peer" && entry.delta_units == 15_000_000 }));
    assert!(engine
        .account_history("relay", 20)
        .iter()
        .any(|entry| { entry.kind == "download_random_relay" && entry.delta_units == 5_000_000 }));
    for account in ["alice", "bob", "relay"] {
        let sum: i128 = engine
            .account_history(account, 1000)
            .iter()
            .map(|entry| entry.delta_units as i128)
            .sum();
        assert_eq!(sum as i64, engine.ledger.balance(account) as i64);
    }
    assert!(engine.ledger.is_conserved());
}

#[test]
fn transfer_tax_cooldown_limit_age_and_links() {
    let mut params = ArcParams::testnet();
    params.transfer_min_interval_slots = 2;
    params.transfer_daily_limit_units = 50_000_000;
    let mut engine = LedgerEngine::new(params, 20).unwrap();
    for peer in ["alice", "bob", "carol"] {
        engine.register_account(peer, false, 0);
    }
    engine.faucet("alice", UNITS_PER_ARC).unwrap();
    engine.faucet("bob", UNITS_PER_ARC).unwrap();
    let receipt = engine.transfer("alice", "bob", 40_000_000, 10).unwrap();
    assert_eq!(receipt.net_units, 36_000_000);
    assert_eq!(receipt.tax_burned_units, 4_000_000);
    assert_eq!(engine.ledger.balance("alice"), 60_000_000);
    assert_eq!(engine.ledger.balance("bob"), 136_000_000);
    assert_eq!(engine.ledger.burned(), 4_000_000);
    assert!(engine.ledger.is_conserved());
    assert!(engine.are_transfer_linked("alice", "bob"));
    assert!(engine.are_transfer_linked("bob", "alice"));
    assert!(!engine.are_transfer_linked("bob", "carol"));
    assert!(engine.transfer("alice", "bob", 1, 11).is_err());
    assert!(engine.transfer("alice", "carol", 20_000_000, 12).is_err());
    let second = engine.transfer("alice", "carol", 10_000_000, 12).unwrap();
    assert_eq!(second.net_units, 9_000_000);
    assert_eq!(engine.ledger.balance("alice"), 50_000_000);
    assert_eq!(engine.ledger.balance("carol"), 9_000_000);
    assert!(engine.are_transfer_linked("alice", "carol"));
    assert!(!engine.are_transfer_linked("bob", "carol"));
    assert!(engine.transfer("alice", "bob", 1, 14).is_err());
    assert!(engine.transfer("alice", "alice", 1, 14).is_err());
    assert!(engine.transfer("alice", "nobody", 1, 14).is_err());
    assert!(engine.ledger.is_conserved());

    // Minimum account age is enforced in 5-minute slots.
    engine.params.transfer_min_account_age_slots = 5;
    engine.register_account("dave", false, 100);
    engine.faucet("dave", UNITS_PER_ARC).unwrap();
    assert!(engine.transfer("dave", "alice", 1_000_000, 102).is_err());
    assert!(engine.transfer("dave", "alice", 1_000_000, 105).is_ok());
}

#[test]
fn download_engine_offsets_escrow_and_conserves_ledger() {
    let params = ArcParams::testnet();
    let mut engine = LedgerEngine::new(params, 3).unwrap();
    for peer in ["buyer", "provider", "peer-1", "relay-1"] {
        engine.register_account(peer, peer == "relay-1", 0);
    }
    engine.faucet("buyer", UNITS_PER_ARC).unwrap();
    engine
        .open_download("dl-1", "buyer", 1000, None, 1)
        .unwrap();
    assert_eq!(engine.ledger.balance("buyer"), 0);
    engine
        .submit_buyer_ack(ack("dl-1", "buyer", "c1", "provider", 500))
        .unwrap();
    // Duplicate ack is ignored.
    engine
        .submit_buyer_ack(ack("dl-1", "buyer", "c1", "provider", 500))
        .unwrap();
    let online_peers = vec!["peer-1".to_string(), "buyer".to_string()];
    let online_relays = vec!["relay-1".to_string()];
    let outcome = engine
        .settle_download("dl-1", &online_peers, &online_relays, 7)
        .unwrap();
    assert_eq!(outcome.provider_payouts.get("provider"), Some(&50_000_000));
    assert_eq!(outcome.random_peer.as_ref().unwrap().0, "peer-1");
    assert_eq!(outcome.random_relay.as_ref().unwrap().0, "relay-1");
    assert_eq!(engine.ledger.balance("buyer"), 0);
    assert_eq!(engine.ledger.balance("provider"), 50_000_000);
    assert_eq!(engine.ledger.balance("peer-1"), 15_000_000);
    assert_eq!(engine.ledger.balance("relay-1"), 5_000_000);
    assert_eq!(engine.ledger.burned(), 30_000_000);
    assert!(engine.ledger.is_conserved());

    // Timeout after complete delivery without settlement: buyer gets no refund; remaining burns.
    engine.register_account("buyer2", false, 0);
    engine.register_account("provider2", false, 0);
    engine.faucet("buyer2", UNITS_PER_ARC).unwrap();
    engine
        .open_download("dl-2", "buyer2", 1000, None, 1)
        .unwrap();
    engine
        .submit_buyer_ack(ack("dl-2", "buyer2", "c1", "provider2", 1000))
        .unwrap();
    let timeout = engine.timeout_download("dl-2").unwrap();
    assert_eq!(timeout.refund_units, 0);
    assert_eq!(engine.ledger.balance("buyer2"), 0);
    assert_eq!(engine.ledger.balance("provider2"), 50_000_000);
    assert_eq!(timeout.burned_units, 50_000_000);
    assert!(engine.ledger.is_conserved());

    // Pure failure (no acks) refunds the buyer in full.
    engine.register_account("buyer3", false, 0);
    engine.faucet("buyer3", UNITS_PER_ARC).unwrap();
    engine
        .open_download("dl-3", "buyer3", 1000, None, 1)
        .unwrap();
    let refund = engine.timeout_download("dl-3").unwrap();
    assert_eq!(refund.refund_units, UNITS_PER_ARC);
    assert_eq!(engine.ledger.balance("buyer3"), UNITS_PER_ARC);
    assert!(engine.ledger.is_conserved());

    // Expired incomplete escrows refund the buyer in full automatically.
    engine.register_account("buyer4", false, 0);
    engine.register_account("provider4", false, 0);
    engine.faucet("buyer4", UNITS_PER_ARC).unwrap();
    engine
        .open_download("dl-4", "buyer4", 1000, Some("book-4"), 100)
        .unwrap();
    engine
        .submit_buyer_ack(ack("dl-4", "buyer4", "c1", "provider4", 100))
        .unwrap();
    assert!(engine.timeout_expired_downloads(699).is_empty());
    let settled = engine.timeout_expired_downloads(700);
    assert_eq!(settled.len(), 1);
    assert_eq!(settled[0].0, "dl-4");
    let outcome = settled[0].1.as_ref().unwrap();
    assert_eq!(outcome.refund_units, UNITS_PER_ARC);
    assert_eq!(outcome.burned_units, 0);
    assert_eq!(engine.ledger.balance("buyer4"), UNITS_PER_ARC);
    assert_eq!(engine.ledger.balance("provider4"), 0);
    assert!(!engine.downloads.contains_key("dl-4"));
    assert!(engine.ledger.is_conserved());
}

#[test]
fn partial_ack_timeout_refunds_buyer_while_unsettled_full_delivery_splits_and_burns() {
    let mut engine = LedgerEngine::new(ArcParams::testnet(), 77).unwrap();
    for peer in ["buyer", "buyer-full", "prov-a", "prov-b"] {
        engine.register_account(peer, false, 0);
    }
    engine.faucet("buyer", UNITS_PER_ARC).unwrap();
    engine
        .open_download("dl-partial", "buyer", 1000, Some("book-p"), 10)
        .unwrap();
    engine
        .submit_buyer_ack(ack("dl-partial", "buyer", "c1", "prov-a", 300))
        .unwrap();
    engine
        .submit_buyer_ack(ack("dl-partial", "buyer", "c2", "prov-b", 100))
        .unwrap();

    // Incomplete failed download (< book_size) refunds the buyer completely.
    let partial_results =
        engine.timeout_expired_downloads(10 + engine.params.download_timeout_secs);
    assert_eq!(partial_results.len(), 1);
    let partial_outcome = partial_results[0].1.as_ref().unwrap();
    assert_eq!(partial_outcome.refund_units, UNITS_PER_ARC);
    assert_eq!(partial_outcome.burned_units, 0);
    assert_eq!(engine.ledger.balance("buyer"), UNITS_PER_ARC);
    assert_eq!(engine.ledger.balance("prov-a"), 0);
    assert_eq!(engine.ledger.balance("prov-b"), 0);

    // Full delivery (>= book_size) left unsettled splits provider pool 3:1 and burns rest.
    engine.faucet("buyer-full", UNITS_PER_ARC).unwrap();
    engine
        .open_download("dl-full-timeout", "buyer-full", 1000, Some("book-f"), 20)
        .unwrap();
    engine
        .submit_buyer_ack(ack("dl-full-timeout", "buyer-full", "c1", "prov-a", 750))
        .unwrap();
    engine
        .submit_buyer_ack(ack("dl-full-timeout", "buyer-full", "c2", "prov-b", 250))
        .unwrap();
    let full_results =
        engine.timeout_expired_downloads(20 + engine.params.download_timeout_secs);
    assert_eq!(full_results.len(), 1);
    let outcome = full_results[0].1.as_ref().unwrap();
    assert_eq!(outcome.refund_units, 0);
    assert_eq!(outcome.provider_payouts.get("prov-a"), Some(&37_500_000));
    assert_eq!(outcome.provider_payouts.get("prov-b"), Some(&12_500_000));
    assert_eq!(outcome.burned_units, 50_000_000);
    assert_eq!(engine.ledger.balance("buyer-full"), 0);
    assert_eq!(engine.ledger.balance("prov-a"), 37_500_000);
    assert_eq!(engine.ledger.balance("prov-b"), 12_500_000);
    assert!(engine.ledger.is_conserved());
}

#[test]
fn sybil_transfer_ring_cannot_unlock_non_catalog_import_reward() {
    let mut engine = LedgerEngine::new(ArcParams::testnet(), 88).unwrap();
    for peer in ["importer", "sybil-a", "sybil-b", "honest-a", "honest-b", "prov", "relay"] {
        engine.register_account(peer, peer == "relay", 0);
    }
    for peer in ["importer", "sybil-a", "sybil-b", "honest-a", "honest-b"] {
        engine.faucet(peer, 3 * UNITS_PER_ARC).unwrap();
    }
    engine.register_non_catalog_candidate("rare-book", "importer");

    // Importer funds sybil buyers directly (leaving transfer-graph links).
    engine
        .transfer("importer", "sybil-a", 5_000_000, 10)
        .unwrap();
    engine
        .transfer("importer", "sybil-b", 5_000_000, 12)
        .unwrap();

    for (idx, buyer) in ["sybil-a", "sybil-b"].iter().enumerate() {
        let dl = format!("dl-sybil-{idx}");
        engine
            .open_download(&dl, buyer, 1000, Some("rare-book"), 20 + idx as u64)
            .unwrap();
        engine
            .submit_buyer_ack(ack(&dl, buyer, "c1", "prov", 200))
            .unwrap();
        engine
            .settle_download(&dl, &["prov".into()], &["relay".into()], 100 + idx as u64)
            .unwrap();
        let linked = engine.are_transfer_linked("importer", buyer);
        assert!(linked);
        let granted = engine
            .record_demand_download("rare-book", buyer, linked, &format!("batch-s-{idx}"), 0)
            .unwrap();
        assert!(granted.is_none());
    }
    assert!(!engine.rewarded_books.contains("rare-book"));

    // Only independent unlinked buyers unlock the non-catalog import reward.
    let g1 = engine
        .record_demand_download(
            "rare-book",
            "honest-a",
            engine.are_transfer_linked("importer", "honest-a"),
            "batch-h-1",
            0,
        )
        .unwrap();
    assert!(g1.is_none());
    let g2 = engine
        .record_demand_download(
            "rare-book",
            "honest-b",
            engine.are_transfer_linked("importer", "honest-b"),
            "batch-h-2",
            0,
        )
        .unwrap();
    assert!(g2.is_some());
    assert!(engine.rewarded_books.contains("rare-book"));
    assert!(engine.ledger.is_conserved());
}

#[test]
fn multi_buyer_multi_provider_mixed_settlement_conserves_supply() {
    let mut engine = LedgerEngine::new(ArcParams::testnet(), 99).unwrap();
    let buyers = ["b1", "b2", "b3", "b4", "b5"];
    let providers = ["p1", "p2", "p3", "p4"];
    let relays = ["r1".to_string(), "r2".to_string()];
    for peer in buyers.iter().chain(providers.iter()) {
        engine.register_account(peer, false, 0);
    }
    for relay in &relays {
        engine.register_account(relay, true, 0);
    }
    let mut total_faucet = 0u64;
    for buyer in buyers {
        let amt = 2 * UNITS_PER_ARC;
        engine.faucet(buyer, amt).unwrap();
        total_faucet += amt;
        engine
            .open_download(&format!("dl-{buyer}"), buyer, 1000, None, 100)
            .unwrap();
    }

    let online_peers: Vec<String> = providers.iter().map(|s| (*s).to_string()).collect();
    // 3 successful multi-provider downloads
    for (idx, buyer) in ["b1", "b2", "b3"].iter().enumerate() {
        let dl = format!("dl-{buyer}");
        engine
            .submit_buyer_ack(ack(&dl, buyer, "c1", providers[idx % 4], 400))
            .unwrap();
        engine
            .submit_buyer_ack(ack(&dl, buyer, "c2", providers[(idx + 1) % 4], 600))
            .unwrap();
        engine
            .settle_download(&dl, &online_peers, &relays, 200 + idx as u64)
            .unwrap();
    }
    // 1 unsettled full-delivery timeout (b4) and 1 incomplete-delivery refund timeout (b5)
    engine
        .submit_buyer_ack(ack("dl-b4", "b4", "c1", "p1", 1000))
        .unwrap();
    engine
        .submit_buyer_ack(ack("dl-b5", "b5", "c1", "p2", 100))
        .unwrap();
    let expired = engine.timeout_expired_downloads(100 + engine.params.download_timeout_secs);
    assert_eq!(expired.len(), 2);

    assert!(engine.downloads.is_empty());
    assert!(engine.ledger.is_conserved());
    let total_balances: u64 = buyers
        .iter()
        .chain(providers.iter())
        .map(|id| engine.ledger.balance(id))
        .chain(relays.iter().map(|id| engine.ledger.balance(id)))
        .sum();
    assert_eq!(total_balances + engine.ledger.burned(), total_faucet);
    assert_eq!(engine.ledger.balance("b5"), 2 * UNITS_PER_ARC);
    assert_eq!(engine.ledger.balance("b4"), UNITS_PER_ARC);
}
