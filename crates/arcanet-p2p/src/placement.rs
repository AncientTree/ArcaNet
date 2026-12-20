//! Deterministic shard placement for "no single node stores a whole book".
//!
//! For each stripe we pick `shards_per_stripe` distinct nodes (ranked by a
//! BLAKE3 hash of book id, stripe index and peer id) and assign shard `j` to
//! the `j`-th ranked node. When at least `shards_per_stripe` nodes are online,
//! every node holds at most one shard per stripe, so no single node can
//! reconstruct the book (K=2 needs any 2 shards).

use libp2p::PeerId;

pub const PLACEMENT_CONTEXT: &str = "arcanet/placement/v1";

/// Minimum number of distinct storage nodes required to place a stripe:
/// one node per shard (max 1 shard per node per stripe).
pub fn min_storage_nodes(shards_per_stripe: usize) -> usize {
    shards_per_stripe.max(1)
}

/// Rank `nodes` for a stripe and return `shards_per_stripe` distinct peers
/// in shard order (index `j` is the node that should store shard `j`).
///
/// Returns `None` when fewer than `shards_per_stripe` distinct nodes exist.
pub fn assign_stripe(
    book_id: &str,
    stripe_index: usize,
    nodes: &[PeerId],
    shards_per_stripe: usize,
) -> Option<Vec<PeerId>> {
    if shards_per_stripe == 0 {
        return None;
    }
    let mut unique: Vec<PeerId> = Vec::with_capacity(nodes.len());
    for peer in nodes {
        if !unique.contains(peer) {
            unique.push(*peer);
        }
    }
    if unique.len() < shards_per_stripe {
        return None;
    }
    let mut scored: Vec<(String, PeerId)> = unique
        .into_iter()
        .map(|peer| {
            let mut hasher = blake3::Hasher::new_derive_key(PLACEMENT_CONTEXT);
            hasher.update(book_id.as_bytes());
            hasher.update(&(stripe_index as u64).to_le_bytes());
            hasher.update(peer.to_bytes().as_slice());
            (hasher.finalize().to_hex().to_string(), peer)
        })
        .collect();
    scored.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.to_string().cmp(&b.1.to_string()))
    });
    Some(
        scored
            .into_iter()
            .take(shards_per_stripe)
            .map(|(_, peer)| peer)
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use libp2p::identity::Keypair;

    fn make_peers(n: usize) -> Vec<PeerId> {
        (0..n)
            .map(|i| {
                let mut seed = [0u8; 32];
                seed[0] = i as u8 + 1;
                let kp = Keypair::ed25519_from_bytes(seed).unwrap();
                PeerId::from(kp.public())
            })
            .collect()
    }

    #[test]
    fn deterministic_and_order_independent() {
        let peers = make_peers(6);
        let a = assign_stripe("book-a", 0, &peers, 4).unwrap();
        let b = assign_stripe("book-a", 0, &peers, 4).unwrap();
        assert_eq!(a, b);
        let mut reversed = peers.clone();
        reversed.reverse();
        let c = assign_stripe("book-a", 0, &reversed, 4).unwrap();
        assert_eq!(a, c);
    }

    #[test]
    fn requires_at_least_one_node_per_shard() {
        let peers = make_peers(3);
        assert!(assign_stripe("book", 0, &peers, 4).is_none());
        let peers = make_peers(4);
        assert!(assign_stripe("book", 0, &peers, 4).is_some());
    }

    #[test]
    fn distinct_nodes_per_stripe() {
        let peers = make_peers(5);
        for stripe in 0..20 {
            let assigned = assign_stripe("book-distinct", stripe, &peers, 4).unwrap();
            assert_eq!(assigned.len(), 4);
            let unique: std::collections::HashSet<_> = assigned.iter().collect();
            assert_eq!(unique.len(), 4);
        }
    }

    #[test]
    fn stripes_vary_assignment_and_keep_every_node_bounded() {
        let peers = make_peers(4);
        let mut counts: std::collections::HashMap<PeerId, usize> = std::collections::HashMap::new();
        for stripe in 0..40 {
            let assigned = assign_stripe("book-balance", stripe, &peers, 4).unwrap();
            // With exactly 4 nodes every node is used once per stripe.
            assert_eq!(assigned.len(), 4);
            for peer in assigned {
                *counts.entry(peer).or_default() += 1;
            }
        }
        for peer in &peers {
            assert_eq!(counts.get(peer).copied().unwrap_or(0), 40);
        }
    }
}
