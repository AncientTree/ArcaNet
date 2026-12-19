/// Payment abstraction for chunk requests.
///
/// Every `ChunkRequest` carries a `voucher: Vec<u8>` produced by this provider.
/// In v0.1 the network is free: [`ZeroCostPaymentProvider`] always returns an
/// empty voucher (0 AC). v1.0 will replace it with a ledger-backed provider
/// without changing the P2P protocol structure.
pub trait PaymentProvider: Send + Sync {
    /// Produce a voucher authorizing a single chunk request.
    fn authorize(&self) -> Vec<u8>;

    /// Human-readable billing amount in AC for status display.
    fn billed_ac(&self) -> f64 {
        0.0
    }
}

/// v0.1 provider: always returns an empty voucher and bills 0 AC.
#[derive(Debug, Default, Clone, Copy)]
pub struct ZeroCostPaymentProvider;

impl PaymentProvider for ZeroCostPaymentProvider {
    fn authorize(&self) -> Vec<u8> {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_cost_provider_returns_empty_voucher() {
        let provider = ZeroCostPaymentProvider;
        assert!(provider.authorize().is_empty());
        assert_eq!(provider.billed_ac(), 0.0);
    }

    #[test]
    fn zero_cost_provider_is_usable_as_trait_object() {
        let provider: Box<dyn PaymentProvider> = Box::new(ZeroCostPaymentProvider);
        assert!(provider.authorize().is_empty());
    }
}
