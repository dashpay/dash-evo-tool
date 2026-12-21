use dash_sdk::dpp::dashcore::Network;
use dash_sdk::dpp::dashcore::hashes::{Hash, HashEngine};
use dash_sdk::dpp::key_wallet::bip32::{ChildIndex, ChildNumber, ExtendedPubKey};
use dash_sdk::platform::Identifier;

use super::DerivationError;
use super::dip14::derive_dashpay_incoming_xpub_dip14;

/// Derive the DashPay incoming funds extended public key for a contact relationship
/// Path: m/9'/coin'/15'/account'/(sender_id)/(recipient_id)
///
/// This creates a unique derivation path for each contact relationship,
/// allowing for unique payment addresses between any two identities. The coin
/// type is selected per network (5' on Mainnet, 1' on Testnet/Devnet/Regtest)
/// so the scanning xpub matches the send-side xpub published to contacts.
///
/// This function uses DIP-14 compliant 256-bit derivation for identity IDs.
pub fn derive_dashpay_incoming_xpub(
    master_seed: &[u8],
    network: Network,
    account: u32,
    sender_id: &Identifier,
    recipient_id: &Identifier,
) -> Result<ExtendedPubKey, DerivationError> {
    // Use the DIP-14 compliant implementation
    derive_dashpay_incoming_xpub_dip14(master_seed, network, account, sender_id, recipient_id)
}

/// Derive a specific payment address for a contact
/// Path: ..../index (where index is the address index)
pub fn derive_payment_address(
    contact_xpub: &ExtendedPubKey,
    index: u32,
) -> Result<dash_sdk::dpp::dashcore::Address, DerivationError> {
    // Derive the specific address key
    let address_key = contact_xpub.derive_pub(&[ChildNumber::Normal(ChildIndex::new(index)?)])?;

    // Convert to Dash address
    // The ExtendedPubKey's public_key is a secp256k1::PublicKey
    // We need to convert it to dashcore::PublicKey
    let secp_pubkey = address_key.public_key;
    let pubkey = dash_sdk::dpp::dashcore::PublicKey::new(secp_pubkey);
    let address = dash_sdk::dpp::dashcore::Address::p2pkh(&pubkey, contact_xpub.network);

    Ok(address)
}

/// Generate the extended public key data for a contact request
/// Returns (parent_fingerprint, chain_code, public_key_bytes)
#[allow(clippy::type_complexity)]
pub fn generate_contact_xpub_data(
    master_seed: &[u8],
    network: Network,
    account: u32,
    sender_id: &Identifier,
    recipient_id: &Identifier,
) -> Result<([u8; 4], [u8; 32], [u8; 33]), DerivationError> {
    // Derive the extended public key for this contact
    let xpub =
        derive_dashpay_incoming_xpub(master_seed, network, account, sender_id, recipient_id)?;

    // Extract the components needed for the contact request
    let parent_fingerprint = xpub.parent_fingerprint.to_bytes();
    let chain_code = xpub.chain_code.to_bytes();

    // Get the public key bytes (33 bytes compressed)
    let public_key_bytes = xpub.public_key.to_compressed();

    Ok((parent_fingerprint, chain_code, public_key_bytes))
}

/// Calculate account reference as specified in DIP-0015
pub fn calculate_account_reference(
    sender_secret_key: &[u8],
    extended_public_key: &ExtendedPubKey,
    account: u32,
    version: u32,
) -> u32 {
    use dash_sdk::dpp::dashcore::hashes::hmac::HmacEngine;
    use dash_sdk::dpp::dashcore::hashes::sha256;

    // Serialize the extended public key
    let xpub_bytes = extended_public_key.encode();

    // Create HMAC-SHA256(senderSecretKey, extendedPublicKey)
    let mut engine = HmacEngine::<sha256::HashEngine>::new(sender_secret_key);
    engine.input(&xpub_bytes);
    let ask = engine.finalize();

    // Take the 28 most significant bits
    let ask_bytes = ask.to_byte_array();
    let ask28 = u32::from_be_bytes([ask_bytes[0], ask_bytes[1], ask_bytes[2], ask_bytes[3]]) >> 4;

    // Prepare account reference
    let shortened_account_bits = account & 0x0FFFFFFF;
    let version_bits = version << 28;

    // Combine: Version | (ASK28 XOR ShortenedAccountBits)
    version_bits | (ask28 ^ shortened_account_bits)
}

#[cfg(test)]
mod tests {
    use super::*;
    use dash_sdk::dpp::key_wallet::bip32::{DerivationPath, ExtendedPrivKey};
    use std::str::FromStr;

    #[test]
    fn test_dashpay_derivation_path() {
        // Test that we can create valid derivation paths
        let path = DerivationPath::from_str("m/9'/5'/15'/0'").unwrap();
        assert_eq!(path.len(), 4);
    }

    #[test]
    fn test_account_reference_calculation() {
        // Test account reference calculation
        let secret_key = crate::test_support::keys::secret_bytes();
        let network = Network::Testnet;
        let master_seed = crate::test_support::keys::seed();

        let master_xprv = ExtendedPrivKey::new_master(network, &master_seed).unwrap();
        let xpub = ExtendedPubKey::from_priv(&master_xprv);

        let account_ref = calculate_account_reference(&secret_key, &xpub, 0, 0);

        // Verify version bits are in the right place
        assert_eq!(account_ref >> 28, 0);
    }

    #[test]
    fn test_derive_payment_address_deterministic() {
        // Test that deriving the same address index gives the same address
        let network = Network::Testnet;
        let master_seed = crate::test_support::keys::seed();

        // Create two test identity IDs
        let sender_bytes = [0x11u8; 32];
        let recipient_bytes = [0x22u8; 32];
        let sender_id = Identifier::from_bytes(&sender_bytes).unwrap();
        let recipient_id = Identifier::from_bytes(&recipient_bytes).unwrap();

        // Derive xpub twice
        let xpub1 =
            derive_dashpay_incoming_xpub(&master_seed, network, 0, &sender_id, &recipient_id)
                .expect("Should derive xpub");
        let xpub2 =
            derive_dashpay_incoming_xpub(&master_seed, network, 0, &sender_id, &recipient_id)
                .expect("Should derive xpub");

        // Derive addresses from both xpubs
        let addr1 = derive_payment_address(&xpub1, 0).expect("Should derive address");
        let addr2 = derive_payment_address(&xpub2, 0).expect("Should derive address");

        // Same seed + identities + index should give same address
        assert_eq!(
            addr1, addr2,
            "Deterministic derivation should produce same address"
        );
    }

    #[test]
    fn test_derive_payment_address_different_indices() {
        // Test that different indices produce different addresses
        let network = Network::Testnet;
        let master_seed = crate::test_support::keys::seed();

        let sender_bytes = [0x11u8; 32];
        let recipient_bytes = [0x22u8; 32];
        let sender_id = Identifier::from_bytes(&sender_bytes).unwrap();
        let recipient_id = Identifier::from_bytes(&recipient_bytes).unwrap();

        let xpub =
            derive_dashpay_incoming_xpub(&master_seed, network, 0, &sender_id, &recipient_id)
                .expect("Should derive xpub");

        let addr0 = derive_payment_address(&xpub, 0).expect("Should derive address at index 0");
        let addr1 = derive_payment_address(&xpub, 1).expect("Should derive address at index 1");
        let addr2 = derive_payment_address(&xpub, 2).expect("Should derive address at index 2");

        // Different indices should produce different addresses
        assert_ne!(
            addr0, addr1,
            "Different indices should produce different addresses"
        );
        assert_ne!(
            addr1, addr2,
            "Different indices should produce different addresses"
        );
        assert_ne!(
            addr0, addr2,
            "Different indices should produce different addresses"
        );
    }

    #[test]
    fn test_generate_contact_xpub_data() {
        // Test generating contact xpub data
        let network = Network::Testnet;
        let master_seed = crate::test_support::keys::seed();

        let sender_bytes = [0x11u8; 32];
        let recipient_bytes = [0x22u8; 32];
        let sender_id = Identifier::from_bytes(&sender_bytes).unwrap();
        let recipient_id = Identifier::from_bytes(&recipient_bytes).unwrap();

        let (fingerprint, chain_code, pubkey) =
            generate_contact_xpub_data(&master_seed, network, 0, &sender_id, &recipient_id)
                .expect("Should generate xpub data");

        // Verify the data has the expected sizes
        assert_eq!(fingerprint.len(), 4, "Fingerprint should be 4 bytes");
        assert_eq!(chain_code.len(), 32, "Chain code should be 32 bytes");
        assert_eq!(
            pubkey.len(),
            33,
            "Public key should be 33 bytes (compressed)"
        );

        // Verify public key is valid compressed format (starts with 0x02 or 0x03)
        assert!(
            pubkey[0] == 0x02 || pubkey[0] == 0x03,
            "Public key should start with 0x02 or 0x03"
        );
    }

    /// Pins DET's DIP-15 account reference: DIP-15 publishes no vector, so the
    /// inputs are DIP-14 Test Vector 1's published seed and final private key.
    #[test]
    fn account_reference_matches_golden_values() {
        let seed = hex::decode(
            "b16d3782e714da7c55a397d5f19104cfed7ffa8036ac514509bbb50807f8ac598eeb26f0797bd8cc221a6cbff2168d90a5e9ee025a5bd977977b9eccd97894bb",
        )
        .unwrap();
        let sender_secret =
            hex::decode("e8781fdef72862968cd9a4d2df34edaf9dcc5b17629ec505f0d2d1a8ed6f9f09")
                .unwrap();
        let master = ExtendedPrivKey::new_master(Network::Testnet, &seed).unwrap();
        let xpub = ExtendedPubKey::from_priv(&master);

        assert_eq!(
            [
                calculate_account_reference(&sender_secret, &xpub, 0, 0),
                calculate_account_reference(&sender_secret, &xpub, 7, 0),
                calculate_account_reference(&sender_secret, &xpub, 0x0ABC_DEF1, 1),
            ],
            [0x08AE_C8F7, 0x08AE_C8F0, 0x1212_1606]
        );
    }

    #[test]
    fn test_account_reference_version_bits() {
        // Test that version bits are correctly placed
        let secret_key = crate::test_support::keys::secret_bytes();
        let network = Network::Testnet;
        let master_seed = crate::test_support::keys::seed();

        let master_xprv = ExtendedPrivKey::new_master(network, &master_seed).unwrap();
        let xpub = ExtendedPubKey::from_priv(&master_xprv);

        // Test version 0
        let ref_v0 = calculate_account_reference(&secret_key, &xpub, 0, 0);
        assert_eq!(ref_v0 >> 28, 0, "Version 0 should have 0 in top 4 bits");

        // Test version 1
        let ref_v1 = calculate_account_reference(&secret_key, &xpub, 0, 1);
        assert_eq!(ref_v1 >> 28, 1, "Version 1 should have 1 in top 4 bits");

        // Test version 15 (max)
        let ref_v15 = calculate_account_reference(&secret_key, &xpub, 0, 15);
        assert_eq!(ref_v15 >> 28, 15, "Version 15 should have 15 in top 4 bits");
    }

    #[test]
    fn test_dashpay_xpub_different_accounts() {
        // Different accounts should produce different xpubs
        let network = Network::Testnet;
        let master_seed = crate::test_support::keys::seed();

        let sender_bytes = [0x11u8; 32];
        let recipient_bytes = [0x22u8; 32];
        let sender_id = Identifier::from_bytes(&sender_bytes).unwrap();
        let recipient_id = Identifier::from_bytes(&recipient_bytes).unwrap();

        let xpub_account0 =
            derive_dashpay_incoming_xpub(&master_seed, network, 0, &sender_id, &recipient_id)
                .expect("Should derive xpub for account 0");
        let xpub_account1 =
            derive_dashpay_incoming_xpub(&master_seed, network, 1, &sender_id, &recipient_id)
                .expect("Should derive xpub for account 1");

        assert_ne!(
            xpub_account0.public_key.to_compressed(),
            xpub_account1.public_key.to_compressed(),
            "Different accounts should produce different xpubs"
        );
    }

    #[test]
    fn test_dashpay_xpub_different_networks() {
        // Different networks should produce different xpubs
        let master_seed = crate::test_support::keys::seed();

        let sender_bytes = [0x11u8; 32];
        let recipient_bytes = [0x22u8; 32];
        let sender_id = Identifier::from_bytes(&sender_bytes).unwrap();
        let recipient_id = Identifier::from_bytes(&recipient_bytes).unwrap();

        let xpub_testnet = derive_dashpay_incoming_xpub(
            &master_seed,
            Network::Testnet,
            0,
            &sender_id,
            &recipient_id,
        )
        .expect("Should derive xpub for testnet");
        let xpub_mainnet = derive_dashpay_incoming_xpub(
            &master_seed,
            Network::Mainnet,
            0,
            &sender_id,
            &recipient_id,
        )
        .expect("Should derive xpub for mainnet");

        // Coin type differs by network (1' testnet, 5' mainnet), so the keys
        // themselves must differ — not just the network tag.
        assert_eq!(xpub_testnet.network, Network::Testnet);
        assert_eq!(xpub_mainnet.network, Network::Mainnet);
        assert_ne!(
            xpub_testnet.public_key.to_compressed(),
            xpub_mainnet.public_key.to_compressed(),
            "different coin types must produce different keys"
        );
    }
}
