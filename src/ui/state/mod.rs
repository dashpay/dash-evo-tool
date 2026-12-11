//! Non-widget UI state: per-screen view-models and async fetch-state caches.
//!
//! Modules here own no egui rendering surface — they are neither `Component`
//! nor `ComponentResponse`. Screens own them and may dispatch `BackendTask`
//! through them; the module placement policy (P14) keeps these out of
//! `ui/components/`, which is reserved for renderable widget types.

pub mod account_summary;
pub mod asset_lock_balance;
pub mod asset_lock_fee;
pub mod avatar_cache;
pub mod contact_detail_view;
pub mod contacts_view;
pub mod derived_key_chooser;
pub mod dpns_contests;
pub mod dpns_vote_cards;
pub mod dpns_vote_operations;
pub mod dpns_vote_state;
pub mod global_nav;
pub mod hub_selection;
pub mod identity_home;
pub mod identity_tokens;
pub mod legacy_recovery;
pub mod locked_wallet_hint;
pub mod masternodes_view;
pub mod own_receive_addresses;
pub mod pending_request;
pub mod send_form;
pub mod spend_limit;
pub mod token_creator;
pub mod tracked_asset_lock_cache;

pub use asset_lock_balance::AssetLockBalanceCache;
pub use asset_lock_fee::{AssetLockFeeCache, AssetLockFeeKey};
pub use avatar_cache::AvatarCache;
pub use pending_request::PendingRequest;
pub use spend_limit::SpendLimitCache;
pub use tracked_asset_lock_cache::TrackedAssetLockCache;
