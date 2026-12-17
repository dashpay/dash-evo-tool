//! Identity key password protection: seal an identity's keys under one
//! per-identity password (Tier-2) or revert them to keyless (Tier-1).
//!
//! Both operate over the identity's existing per-key vault labels, in place
//! (same-label upsert), so there is no second label to orphan and the classic
//! "vault-write BEFORE sidecar" crash-safety ordering collapses to "vault first,
//! then the cosmetic hint sidecar." Crash mid-iteration leaves a recoverable
//! mix (some keys Tier-2, some Tier-1) — every label always holds a complete,
//! readable secret, and re-running with the same password finishes the job
//! (idempotent: an already-converted key is skipped).

use std::collections::BTreeSet;

use dash_sdk::dpp::identity::KeyID;
use dash_sdk::dpp::identity::accessors::IdentityGettersV0;
use dash_sdk::platform::Identifier;
use platform_wallet_storage::secrets::SecretString;

use super::BackendTaskSuccessResult;
use crate::backend_task::error::TaskError;
use crate::context::AppContext;
use crate::model::identity_key_protection::validate_protection_password;
use crate::model::qualified_identity::encrypted_key_storage::KeyStorage;
use crate::model::qualified_identity::identity_meta::IdentityMeta;
use crate::model::qualified_identity::{PrivateKeyTarget, QualifiedIdentity};
use crate::model::secret::Secret;
use crate::wallet_backend::IdentityKeyView;
use crate::wallet_backend::secret_seam::SecretScheme;

/// Every `(target, key_id)` of an identity, the iteration unit for both
/// protection changes.
type IdentityKeySet = BTreeSet<(PrivateKeyTarget, KeyID)>;

impl AppContext {
    /// Opt-in: seal this identity's keyless vault keys Tier-2 under one
    /// per-identity `password`, then record `hint` for the prompt copy.
    ///
    /// Holds this identity's
    /// [`identity_record_lock`](AppContext::identity_record_lock) for the whole
    /// protection change: it decides which password every one of the
    /// identity's keys opens under, so it must not interleave with another
    /// writer that seals keys of its own — see
    /// [`recover_legacy_identity_data`](AppContext::recover_legacy_identity_data).
    pub(super) fn protect_identity_keys(
        &self,
        identity_id: Identifier,
        password: Secret,
        hint: Option<String>,
    ) -> Result<BackendTaskSuccessResult, TaskError> {
        // Backend = authoritative validation: re-enforce the password
        // policy here, not only in the UI, so a future MCP/CLI caller cannot
        // seal under a too-short password.
        validate_protection_password(&password)?;

        let lock = self.identity_record_lock(identity_id);
        let _guard = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let qi = self
            .get_identity_by_id(&identity_id)?
            .ok_or(TaskError::IdentityNotFoundLocally)?;

        self.protect_loaded_identity_keys(&qi, &password, hint)
    }

    /// Seal an ALREADY-LOADED identity's keyless vault keys Tier-2 under one
    /// per-identity `password`, then record `hint`. Split from
    /// [`Self::protect_identity_keys`] so the fail-closed guard, the seal, and
    /// the success result are exercised on a real `qi` as the task runs them —
    /// proving the guard is wired into the protect path, not merely callable.
    /// The caller must hold this identity's record guard through the seal.
    fn protect_loaded_identity_keys(
        &self,
        qi: &QualifiedIdentity,
        password: &Secret,
        hint: Option<String>,
    ) -> Result<BackendTaskSuccessResult, TaskError> {
        let identity_id = qi.identity.id();

        // Fail-closed: any resident plaintext key left by an incomplete
        // startup migration has an `Absent` label `seal_identity_keys` would
        // skip, so refuse here rather than emit a false-protected result.
        reject_resident_identity_plaintext(&qi.private_keys)?;

        let backend = self.wallet_backend()?;
        let id = identity_id.to_buffer();
        let mut keys = qi.private_keys.keys_set();
        keys.extend(self.retained_identity_import_keys(&identity_id)?);
        let view = IdentityKeyView::new(backend.secret_store(), id);
        let pw = SecretString::new(password.expose_secret());

        // Vault first (the funds-/protection-safe part).
        let count = seal_identity_keys(&view, &keys, &pw)?;

        // Then the cosmetic hint sidecar — best-effort: the keys are already
        // protected, so a sidecar write failure must not report the opt-in as
        // failed (it would only cost the prompt hint).
        let hint = hint.filter(|h| !h.trim().is_empty());
        if let Err(e) = backend.identity_meta().set(
            self.network,
            &id,
            &IdentityMeta {
                password_hint: hint,
            },
        ) {
            tracing::warn!(
                target = "backend_task::identity::protect_identity_keys",
                identity = %identity_id,
                error = ?e,
                "Identity keys sealed, but recording the password hint failed",
            );
        }

        tracing::info!(
            target = "backend_task::identity::protect_identity_keys",
            identity = %identity_id,
            count,
            "Sealed identity keys under a per-identity password",
        );
        Ok(BackendTaskSuccessResult::IdentityKeysProtected { identity_id, count })
    }

    /// Opt-out: revert this identity's password-protected vault keys to
    /// keyless (Tier-1) after verifying `password`, then drop the hint sidecar.
    ///
    /// Holds this identity's
    /// [`identity_record_lock`](AppContext::identity_record_lock) for the same
    /// reason [`Self::protect_identity_keys`] does.
    pub(super) fn unprotect_identity_keys(
        &self,
        identity_id: Identifier,
        password: Secret,
    ) -> Result<BackendTaskSuccessResult, TaskError> {
        let lock = self.identity_record_lock(identity_id);
        let _guard = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let qi = self
            .get_identity_by_id(&identity_id)?
            .ok_or(TaskError::IdentityNotFoundLocally)?;
        let backend = self.wallet_backend()?;
        let id = qi.identity.id().to_buffer();
        let mut keys = qi.private_keys.keys_set();
        keys.extend(self.retained_identity_import_keys(&identity_id)?);
        let view = IdentityKeyView::new(backend.secret_store(), id);
        let pw = SecretString::new(password.expose_secret());

        // Vault downgrade first (a wrong password aborts before any key is
        // touched, since all keys share the one per-identity password).
        let reverted = unseal_identity_keys(&view, &keys, &pw)?;

        // Then drop the now-irrelevant hint sidecar — best-effort: the keys are
        // already keyless, so a stale hint is harmless and must not fail opt-out.
        if let Err(e) = backend.identity_meta().delete(self.network, &id) {
            tracing::warn!(
                target = "backend_task::identity::protect_identity_keys",
                identity = %identity_id,
                error = ?e,
                "Identity protection removed, but deleting the password hint failed",
            );
        }

        tracing::info!(
            target = "backend_task::identity::protect_identity_keys",
            identity = %identity_id,
            reverted,
            "Removed per-identity password protection",
        );
        Ok(BackendTaskSuccessResult::IdentityKeysUnprotected { identity_id })
    }
}

/// Protection and import preflights reject an
/// identity that still carries resident plaintext (`Clear`/`AlwaysClear`) keys
/// on disk. Such a
/// key means the startup vault migration did not complete — its vault
/// write failed, or it was skipped on an already-protected identity — so the key
/// has no vault label and [`seal_identity_keys`] would silently skip its
/// `Absent` scheme and report a false success. Wallet-derived
/// (`AtWalletDerivationPath`) and already-vaulted (`InVault`) keys carry no
/// resident plaintext, so a legitimately keyless / wallet-derived identity is
/// never rejected.
///
/// Also rejects legacy `Encrypted` keys (decode-only, no current producer):
/// their vault scheme is also `Absent`, so the seal step would silently skip
/// them and issue a false-protected result. See [`KeyStorage::has_encrypted_legacy_keys`].
///
/// The two rejections carry DIFFERENT recovery actions, so they map to distinct
/// errors: resident plaintext is retried by the startup migration on the next
/// launch ([`TaskError::IdentityKeyProtectionIncomplete`] → "close and reopen"),
/// whereas a legacy `Encrypted` key has no migration path
/// ([`TaskError::IdentityKeyProtectionLegacyFormat`] → "load the identity again").
/// Legacy keys are checked first: re-loading the identity also clears any
/// resident plaintext, so it is the single action that resolves both.
pub(super) fn reject_resident_identity_plaintext(
    private_keys: &KeyStorage,
) -> Result<(), TaskError> {
    if private_keys.has_encrypted_legacy_keys() {
        return Err(TaskError::IdentityKeyProtectionLegacyFormat);
    }
    if private_keys.has_plaintext_for_vault() {
        return Err(TaskError::IdentityKeyProtectionIncomplete);
    }
    Ok(())
}

/// Seal every keyless (`Unprotected`) vault key in `keys` Tier-2 under
/// `password`, returning how many were newly sealed. Idempotent: an
/// already-`Protected` key is skipped, and an `Absent` key (not vault-stored —
/// a wallet-derived or resident-plaintext key, protected by other means) is
/// skipped. Crash-safe: the same-label upsert never loses a key, so a re-run
/// finishes a partial protection change.
///
/// At-rest residual (known): the in-place upsert replaces the value at
/// the label, but the PRE-opt-in keyless plaintext may persist in freed
/// filesystem blocks (atomic-rename/copy-on-write residue, filesystem-owned)
/// until those blocks are reused. This is a strict improvement over the keyless
/// default and matches the residual already accepted for the seed/single-key
/// Tier-2 re-wrap; secure-erase of freed blocks is out of this layer's control.
fn seal_identity_keys(
    view: &IdentityKeyView<'_>,
    keys: &IdentityKeySet,
    password: &SecretString,
) -> Result<usize, TaskError> {
    // One-password invariant: a Mixed-state "Finish protecting" re-run
    // (some keys already Tier-2 from a prior partial opt-in, some still keyless)
    // must not seal the remaining keys under a DIFFERENT password than the
    // existing ones. Verify the supplied password opens every already-`Protected`
    // key BEFORE mutating any label, so a mismatch returns up front with zero
    // state changes — the identity can never be split across two passwords.
    verify_existing_protection_password(view, keys, password)?;

    let mut sealed = 0usize;
    for (target, key_id) in keys {
        match view.scheme(target, *key_id)? {
            SecretScheme::Unprotected => {
                let raw = view
                    .get(target, *key_id)?
                    .ok_or(TaskError::IdentityKeyMissing)?;
                view.store_protected(target, *key_id, &raw, password)?;
                sealed += 1;
            }
            SecretScheme::Protected | SecretScheme::Absent => {}
        }
    }
    Ok(sealed)
}

/// Verify `password` opens EVERY already-`Protected` key in `keys`, before any
/// vault mutation. Both protection changes call this up front so they are atomic
/// by construction: if `password` fails to open any protected key, the mismatch
/// surfaces from `get_protected` as [`TaskError::IdentityKeyPassphraseIncorrect`]
/// (no oracle) with zero state changes — opt-in can't seal the rest under a
/// second password, and opt-out can't strip a prefix before aborting. Keyless
/// (`Unprotected`) and `Absent` keys impose no password constraint and are skipped.
fn verify_existing_protection_password(
    view: &IdentityKeyView<'_>,
    keys: &IdentityKeySet,
    password: &SecretString,
) -> Result<(), TaskError> {
    for (target, key_id) in keys {
        if view.scheme(target, *key_id)? == SecretScheme::Protected {
            view.get_protected(target, *key_id, password)?
                .ok_or(TaskError::IdentityKeyMissing)?;
        }
    }
    Ok(())
}

/// Revert every `Protected` vault key in `keys` to keyless (Tier-1), verifying
/// `password`, returning how many were reverted. Idempotent: an already-keyless
/// (`Unprotected`) or `Absent` key is skipped. Crash-safe: the in-place
/// downgrade never loses a key, so a re-run finishes a partial opt-out.
fn unseal_identity_keys(
    view: &IdentityKeyView<'_>,
    keys: &IdentityKeySet,
    password: &SecretString,
) -> Result<usize, TaskError> {
    // Atomic opt-out: prove `password` opens EVERY `Protected` key
    // BEFORE downgrading any label (mirrors the opt-in preflight), so a password
    // that opens only a prefix can't leave that prefix stripped. Mismatch → no-op.
    verify_existing_protection_password(view, keys, password)?;

    let mut reverted = 0usize;
    for (target, key_id) in keys {
        if view.scheme(target, *key_id)? == SecretScheme::Protected {
            let raw = view
                .get_protected(target, *key_id, password)?
                .ok_or(TaskError::IdentityKeyMissing)?;
            view.store_unprotected(target, *key_id, &raw)?;
            reverted += 1;
        }
    }
    Ok(reverted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    use std::collections::BTreeMap;

    use platform_wallet_storage::secrets::SecretStore;
    use zeroize::Zeroizing;

    use crate::model::qualified_identity::encrypted_key_storage::{
        PrivateKeyData, WalletDerivationPath,
    };
    use crate::model::qualified_identity::qualified_identity_public_key::QualifiedIdentityPublicKey;
    use crate::model::qualified_identity::{IdentityStatus, IdentityType, QualifiedIdentity};
    use crate::wallet_backend::single_key::open_secret_store;
    use dash_sdk::dpp::dashcore::Network;
    use dash_sdk::dpp::identity::Identity;
    use dash_sdk::dpp::identity::identity_public_key::accessors::v0::IdentityPublicKeyGettersV0;
    use dash_sdk::dpp::key_wallet::bip32::DerivationPath;
    use dash_sdk::dpp::version::PlatformVersion;
    use dash_sdk::platform::{Identifier, IdentityPublicKey};

    fn fresh_store(dir: &std::path::Path) -> Arc<SecretStore> {
        Arc::new(open_secret_store(&dir.join("secrets.pwsvault")).expect("open vault"))
    }

    fn key_set(pairs: &[(PrivateKeyTarget, KeyID)]) -> IdentityKeySet {
        pairs.iter().cloned().collect()
    }

    const M: PrivateKeyTarget = PrivateKeyTarget::PrivateKeyOnMainIdentity;
    const V: PrivateKeyTarget = PrivateKeyTarget::PrivateKeyOnVoterIdentity;

    /// Opt-in seals every keyless key Tier-2, the round-trips back under the
    /// password, and a re-run seals nothing (idempotent).
    #[test]
    fn seal_then_idempotent_rerun() {
        let secret_a0 = crate::test_support::keys::secret_bytes();
        let secret_a1 = crate::test_support::keys::secret_bytes();
        let secret_b0 = crate::test_support::keys::secret_bytes();
        let dir = tempfile::tempdir().unwrap();
        let store = fresh_store(dir.path());
        let view = IdentityKeyView::new(&store, [0x01u8; 32]);
        view.store(&M, 0, &secret_a0).unwrap();
        view.store(&M, 1, &secret_a1).unwrap();
        view.store(&V, 0, &secret_b0).unwrap();
        let keys = key_set(&[(M, 0), (M, 1), (V, 0)]);
        let pw = SecretString::new("one-identity-password");

        let sealed = seal_identity_keys(&view, &keys, &pw).unwrap();
        assert_eq!(sealed, 3, "all three keyless keys sealed");
        for (t, k) in &keys {
            assert_eq!(view.scheme(t, *k).unwrap(), SecretScheme::Protected);
        }
        assert_eq!(
            *view.get_protected(&M, 1, &pw).unwrap().unwrap(),
            secret_a1,
            "sealed key round-trips under the password",
        );

        // Re-run seals nothing — already protected.
        assert_eq!(seal_identity_keys(&view, &keys, &pw).unwrap(), 0);
    }

    /// Opt-out reverts every protected key to keyless and a re-run reverts
    /// nothing (idempotent); the exact bytes survive the round trip.
    #[test]
    fn unseal_then_idempotent_rerun() {
        let secret_c0 = crate::test_support::keys::secret_bytes();
        let secret_c1 = crate::test_support::keys::secret_bytes();
        let dir = tempfile::tempdir().unwrap();
        let store = fresh_store(dir.path());
        let view = IdentityKeyView::new(&store, [0x02u8; 32]);
        let pw = SecretString::new("one-identity-password");
        view.store_protected(&M, 0, &secret_c0, &pw).unwrap();
        view.store_protected(&M, 1, &secret_c1, &pw).unwrap();
        let keys = key_set(&[(M, 0), (M, 1)]);

        let reverted = unseal_identity_keys(&view, &keys, &pw).unwrap();
        assert_eq!(reverted, 2);
        assert_eq!(view.scheme(&M, 0).unwrap(), SecretScheme::Unprotected);
        assert_eq!(*view.get(&M, 1).unwrap().unwrap(), secret_c1);

        assert_eq!(unseal_identity_keys(&view, &keys, &pw).unwrap(), 0);
    }

    /// A wrong opt-out password aborts on the FIRST protected key, before any
    /// key is downgraded — no partial, silent strip.
    #[test]
    fn unseal_wrong_password_aborts_without_downgrade() {
        let secret_d0 = crate::test_support::keys::secret_bytes();
        let secret_d1 = crate::test_support::keys::secret_bytes();
        let dir = tempfile::tempdir().unwrap();
        let store = fresh_store(dir.path());
        let view = IdentityKeyView::new(&store, [0x03u8; 32]);
        let pw = SecretString::new("the-right-password-aa");
        view.store_protected(&M, 0, &secret_d0, &pw).unwrap();
        view.store_protected(&M, 1, &secret_d1, &pw).unwrap();
        let keys = key_set(&[(M, 0), (M, 1)]);

        let err = unseal_identity_keys(&view, &keys, &SecretString::new("wrong-password-bbbb"))
            .expect_err("wrong password");
        assert!(
            matches!(err, TaskError::IdentityKeyPassphraseIncorrect),
            "expected IdentityKeyPassphraseIncorrect, got {err:?}"
        );
        // Both keys remain protected — nothing was downgraded.
        assert_eq!(view.scheme(&M, 0).unwrap(), SecretScheme::Protected);
        assert_eq!(view.scheme(&M, 1).unwrap(), SecretScheme::Protected);
    }

    /// Atomic opt-out (CWE-460): on a Mixed-password identity — key 0
    /// sealed under password A, key 1 under password B — an opt-out with
    /// password A must NOT downgrade the key it CAN open before aborting on the
    /// one it cannot. The one-password invariant forbids this state, but a
    /// tampered or legacy vault could still present it, so opt-out must be
    /// all-or-nothing by construction. The all-keys preflight rejects up front
    /// with `IdentityKeyPassphraseIncorrect`, leaving BOTH keys protected — no
    /// silent partial protection downgrade. Without the preflight, key 0 (which
    /// password A opens, and which sorts first) would be stripped to keyless
    /// plaintext while key 1 stayed sealed.
    #[test]
    fn unseal_mixed_password_aborts_without_partial_downgrade() {
        let secret_80 = crate::test_support::keys::secret_bytes();
        let secret_81 = crate::test_support::keys::secret_bytes();
        let dir = tempfile::tempdir().unwrap();
        let store = fresh_store(dir.path());
        let view = IdentityKeyView::new(&store, [0x08u8; 32]);
        let pw_a = SecretString::new("password-for-key-zero");
        let pw_b = SecretString::new("password-for-key-one-");
        // (M, 0) sorts before (M, 1): a downgrade-as-you-go loop would reach
        // key 0 first and strip it before failing the password check on key 1.
        view.store_protected(&M, 0, &secret_80, &pw_a).unwrap();
        view.store_protected(&M, 1, &secret_81, &pw_b).unwrap();
        let keys = key_set(&[(M, 0), (M, 1)]);

        let err = unseal_identity_keys(&view, &keys, &pw_a)
            .expect_err("password A does not open key 1 — opt-out must abort");
        assert!(
            matches!(err, TaskError::IdentityKeyPassphraseIncorrect),
            "expected IdentityKeyPassphraseIncorrect, got {err:?}"
        );
        // Neither key was downgraded: key 0 — which password A COULD open — is
        // still Protected because the preflight ran before any mutation.
        assert_eq!(view.scheme(&M, 0).unwrap(), SecretScheme::Protected);
        assert_eq!(view.scheme(&M, 1).unwrap(), SecretScheme::Protected);
        // The sealed bytes are intact under each key's original password.
        assert_eq!(
            *view.get_protected(&M, 0, &pw_a).unwrap().unwrap(),
            secret_80
        );
        assert_eq!(
            *view.get_protected(&M, 1, &pw_b).unwrap().unwrap(),
            secret_81
        );
    }

    /// A partial-crash mix (some keys Tier-2, some Tier-1) re-runs to a clean,
    /// fully-protected state — the same-label upsert never loses a key.
    #[test]
    fn seal_finishes_a_partial_mix() {
        let secret_e0 = crate::test_support::keys::secret_bytes();
        let secret_e1 = crate::test_support::keys::secret_bytes();
        let dir = tempfile::tempdir().unwrap();
        let store = fresh_store(dir.path());
        let view = IdentityKeyView::new(&store, [0x04u8; 32]);
        let pw = SecretString::new("one-identity-password");
        // Simulate a crash mid opt-in: key 0 sealed, key 1 still keyless.
        view.store_protected(&M, 0, &secret_e0, &pw).unwrap();
        view.store(&M, 1, &secret_e1).unwrap();
        let keys = key_set(&[(M, 0), (M, 1)]);

        let sealed = seal_identity_keys(&view, &keys, &pw).unwrap();
        assert_eq!(sealed, 1, "only the still-keyless key is sealed");
        assert_eq!(view.scheme(&M, 0).unwrap(), SecretScheme::Protected);
        assert_eq!(view.scheme(&M, 1).unwrap(), SecretScheme::Protected);
        assert_eq!(*view.get_protected(&M, 0, &pw).unwrap().unwrap(), secret_e0);
        assert_eq!(*view.get_protected(&M, 1, &pw).unwrap().unwrap(), secret_e1);
    }

    /// One-password invariant: a Mixed-state "Finish protecting" re-run
    /// supplied with a DIFFERENT password than the already-sealed key is
    /// rejected up front with `IdentityKeyPassphraseIncorrect`, leaving every
    /// key untouched — the identity can never be split across two passwords.
    /// Re-running with the ORIGINAL password finishes the job, sealing all keys
    /// under that one password.
    #[test]
    fn seal_rejects_mismatched_password_on_mixed_identity() {
        let secret_f0 = crate::test_support::keys::secret_bytes();
        let secret_f1 = crate::test_support::keys::secret_bytes();
        let dir = tempfile::tempdir().unwrap();
        let store = fresh_store(dir.path());
        let view = IdentityKeyView::new(&store, [0x07u8; 32]);
        let original = SecretString::new("the-original-password");
        // Crash mid opt-in: key 0 sealed under the original password, key 1
        // still keyless.
        view.store_protected(&M, 0, &secret_f0, &original).unwrap();
        view.store(&M, 1, &secret_f1).unwrap();
        let keys = key_set(&[(M, 0), (M, 1)]);

        // A re-run with a DIFFERENT password is rejected before any sealing.
        let err = seal_identity_keys(&view, &keys, &SecretString::new("a-different-password"))
            .expect_err("mismatched password must be rejected");
        assert!(
            matches!(err, TaskError::IdentityKeyPassphraseIncorrect),
            "expected IdentityKeyPassphraseIncorrect, got {err:?}"
        );
        // Nothing changed: key 0 still Protected (under the original password),
        // key 1 still keyless — no split, no partial seal.
        assert_eq!(view.scheme(&M, 0).unwrap(), SecretScheme::Protected);
        assert_eq!(view.scheme(&M, 1).unwrap(), SecretScheme::Unprotected);

        // Re-running with the ORIGINAL password finishes the job: both keys end
        // sealed under the one per-identity password.
        let sealed = seal_identity_keys(&view, &keys, &original).unwrap();
        assert_eq!(sealed, 1, "only the still-keyless key is sealed");
        assert_eq!(view.scheme(&M, 1).unwrap(), SecretScheme::Protected);
        assert_eq!(
            *view.get_protected(&M, 0, &original).unwrap().unwrap(),
            secret_f0
        );
        assert_eq!(
            *view.get_protected(&M, 1, &original).unwrap().unwrap(),
            secret_f1
        );
    }

    /// `Absent` keys (not vault-stored — wallet-derived/resident) are skipped by
    /// both directions without error.
    #[test]
    fn absent_keys_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let store = fresh_store(dir.path());
        let view = IdentityKeyView::new(&store, [0x05u8; 32]);
        let pw = SecretString::new("one-identity-password");
        let keys = key_set(&[(M, 7), (V, 9)]); // nothing stored under these
        assert_eq!(seal_identity_keys(&view, &keys, &pw).unwrap(), 0);
        assert_eq!(unseal_identity_keys(&view, &keys, &pw).unwrap(), 0);
    }

    /// The backend enforces the password policy — a too-short password
    /// is rejected with the typed error before any sealing, regardless of the UI.
    #[test]
    fn weak_password_is_rejected_by_backend_policy() {
        let err = validate_protection_password(&Secret::new("short")).expect_err("too short");
        assert!(
            matches!(err, TaskError::SingleKeyPassphraseTooShort { .. }),
            "expected SingleKeyPassphraseTooShort, got {err:?}"
        );
        // A policy-compliant password passes.
        validate_protection_password(&Secret::new("long-enough-password"))
            .expect("compliant password accepted");
    }

    /// A full round trip with a Zeroizing-backed raw key proves the bytes are
    /// preserved through seal → unseal.
    #[test]
    fn seal_unseal_round_trip_preserves_bytes() {
        let secret_5a = crate::test_support::keys::secret_bytes();
        let dir = tempfile::tempdir().unwrap();
        let store = fresh_store(dir.path());
        let view = IdentityKeyView::new(&store, [0x06u8; 32]);
        let raw = Zeroizing::new(secret_5a);
        view.store(&M, 0, &raw).unwrap();
        let keys = key_set(&[(M, 0)]);
        let pw = SecretString::new("round-trip-password-x");

        seal_identity_keys(&view, &keys, &pw).unwrap();
        unseal_identity_keys(&view, &keys, &pw).unwrap();
        assert_eq!(*view.get(&M, 0).unwrap().unwrap(), *raw);
    }

    /// A `KeyStorage` holding a single resident-plaintext `Clear` key — the state
    /// the startup vault migration leaves behind when its vault write failed or
    /// was skipped, so the key's vault label is `Absent`.
    fn ks_with_resident_clear() -> KeyStorage {
        let secret_cc = crate::test_support::keys::secret_bytes();
        let pv = PlatformVersion::latest();
        let mut ks = KeyStorage::default();
        let k = IdentityPublicKey::random_key(1, Some(1), pv);
        ks.insert_at(
            (M, k.id()),
            (
                QualifiedIdentityPublicKey::from(k),
                PrivateKeyData::Clear(secret_cc),
            ),
        );
        ks
    }

    /// A `KeyStorage` holding a single legacy `Encrypted` key — the decode-only
    /// variant an old DET version left behind. Its vault scheme is `Absent` (no
    /// migration path), so the seal step would silently skip it.
    fn ks_with_encrypted_legacy() -> KeyStorage {
        let pv = PlatformVersion::latest();
        let mut ks = KeyStorage::default();
        let k = IdentityPublicKey::random_key(1, Some(1), pv);
        ks.insert_at(
            (M, k.id()),
            (
                QualifiedIdentityPublicKey::from(k),
                PrivateKeyData::Encrypted(vec![0x33; 48]),
            ),
        );
        ks
    }

    /// A `KeyStorage` whose keys are all legitimately not-resident: one already
    /// vault-backed (`InVault`) and one wallet-derived (`AtWalletDerivationPath`,
    /// whose vault scheme is `Absent` by design, not by a failed migration).
    fn ks_invault_plus_wallet_derived() -> KeyStorage {
        let pv = PlatformVersion::latest();
        let mut ks = KeyStorage::default();
        let vaulted = IdentityPublicKey::random_key(1, Some(1), pv);
        ks.insert_at(
            (M, vaulted.id()),
            (
                QualifiedIdentityPublicKey::from(vaulted),
                PrivateKeyData::InVault,
            ),
        );
        let derived = IdentityPublicKey::random_key(2, Some(2), pv);
        ks.insert_at(
            (M, derived.id()),
            (
                QualifiedIdentityPublicKey::from(derived),
                PrivateKeyData::AtWalletDerivationPath(WalletDerivationPath {
                    wallet_seed_hash: [0x07; 32],
                    derivation_path: DerivationPath::from(vec![]),
                }),
            ),
        );
        ks
    }

    /// A keyless `QualifiedIdentity` with two resident-plaintext keys (`Clear`
    /// and `AlwaysClear`) plus one wallet-derived key — the normal opt-in shape
    /// after a fresh import.
    fn qi_clear_pair_plus_wallet_derived() -> QualifiedIdentity {
        let secret_a0 = crate::test_support::keys::secret_bytes();
        let secret_b0 = crate::test_support::keys::secret_bytes();
        let pv = PlatformVersion::latest();
        let mut ks = KeyStorage::default();
        let a = IdentityPublicKey::random_key(1, Some(1), pv);
        ks.insert_at(
            (M, a.id()),
            (
                QualifiedIdentityPublicKey::from(a),
                PrivateKeyData::Clear(secret_a0),
            ),
        );
        let b = IdentityPublicKey::random_key(2, Some(2), pv);
        ks.insert_at(
            (M, b.id()),
            (
                QualifiedIdentityPublicKey::from(b),
                PrivateKeyData::AlwaysClear(secret_b0),
            ),
        );
        let derived = IdentityPublicKey::random_key(3, Some(3), pv);
        ks.insert_at(
            (M, derived.id()),
            (
                QualifiedIdentityPublicKey::from(derived),
                PrivateKeyData::AtWalletDerivationPath(WalletDerivationPath {
                    wallet_seed_hash: [0x07; 32],
                    derivation_path: DerivationPath::from(vec![]),
                }),
            ),
        );
        let identity =
            Identity::create_basic_identity(Identifier::default(), pv).expect("basic identity");
        QualifiedIdentity {
            identity,
            associated_voter_identity: None,
            associated_operator_identity: None,
            associated_owner_key_id: None,
            identity_type: IdentityType::User,
            alias: None,
            private_keys: ks,
            dpns_names: vec![],
            associated_wallets: BTreeMap::new(),
            secret_access: None,
            wallet_index: None,
            top_ups: BTreeMap::new(),
            status: IdentityStatus::Active,
            network: Network::Testnet,
        }
    }

    /// Fail-closed: an identity still carrying a resident-plaintext key
    /// (the startup vault migration did not move it, so its vault label is
    /// `Absent`) is rejected at the protect boundary rather than reported as
    /// protected — the false-`IdentityKeysProtected{count:0}` regression.
    #[test]
    fn protect_rejects_resident_plaintext_key() {
        let ks = ks_with_resident_clear();
        let err = reject_resident_identity_plaintext(&ks)
            .expect_err("resident plaintext must fail closed");
        assert!(
            matches!(err, TaskError::IdentityKeyProtectionIncomplete),
            "expected IdentityKeyProtectionIncomplete, got {err:?}"
        );
    }

    /// Fail-closed: an identity carrying a legacy `Encrypted` key (no
    /// migration path) is rejected with the dedicated
    /// [`TaskError::IdentityKeyProtectionLegacyFormat`] — NOT the resident-
    /// plaintext `IdentityKeyProtectionIncomplete` — so the user is told to load
    /// the identity again rather than uselessly close and reopen.
    #[test]
    fn protect_rejects_legacy_encrypted_key_with_distinct_error() {
        let ks = ks_with_encrypted_legacy();
        let err = reject_resident_identity_plaintext(&ks)
            .expect_err("legacy Encrypted key must fail closed");
        assert!(
            matches!(err, TaskError::IdentityKeyProtectionLegacyFormat),
            "expected IdentityKeyProtectionLegacyFormat, got {err:?}"
        );
    }

    /// No false positive: an identity whose keys are wallet-derived
    /// (`AtWalletDerivationPath`, legitimately `Absent`) or already vault-backed
    /// (`InVault`) carries no resident plaintext and is accepted — opt-in must
    /// not regress for normal identities.
    #[test]
    fn protect_accepts_wallet_derived_and_vaulted_keys() {
        let ks = ks_invault_plus_wallet_derived();
        reject_resident_identity_plaintext(&ks)
            .expect("wallet-derived / already-vaulted keys must not be rejected");
    }

    /// End-to-end no-false-positive: a normal keyless opt-in still succeeds. The
    /// insert migrates the two resident-plaintext keys into the keyless vault,
    /// `protect_identity_keys` passes the fail-closed guard, seals exactly those
    /// two keys Tier-2, and skips the wallet-derived (`Absent`) key.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn protect_normal_opt_in_seals_vault_keys_and_skips_wallet_derived() {
        use crate::app_dir::ensure_env_file;
        use crate::backend_task::TaskResult;
        use crate::context::connection_status::ConnectionStatus;
        use crate::database::test_helpers::create_database_at_path;
        use crate::utils::egui_mpsc::SenderAsync;
        use crate::utils::tasks::TaskManager;

        // Offline wired AppContext (no network I/O) so the secret store is a real,
        // writable vault the insert/opt-in paths can migrate into.
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let data_dir = temp_dir.path().to_path_buf();
        ensure_env_file(&data_dir).expect("write .env");
        let db = Arc::new(create_database_at_path(&data_dir.join("data.db")).expect("db"));
        let app_kv = AppContext::open_app_kv(&data_dir).expect("app kv");
        let secret_store = AppContext::open_secret_store(&data_dir).expect("secret store");
        let ctx = AppContext::new(
            data_dir,
            Network::Testnet,
            db,
            Arc::new(TaskManager::new()),
            Arc::new(ConnectionStatus::new()),
            egui::Context::default(),
            app_kv,
            secret_store,
            crate::model::user_role::UserRoleCell::default(),
        )
        .expect("offline testnet AppContext::new");
        let (tx, _rx) = tokio::sync::mpsc::channel::<TaskResult>(32);
        let sender = SenderAsync::new(tx, ctx.egui_ctx().clone());
        ctx.ensure_wallet_backend(sender)
            .await
            .expect("wire wallet backend offline");

        let qi = qi_clear_pair_plus_wallet_derived();
        let identity_id = qi.identity.id();
        ctx.insert_local_qualified_identity(&qi, &None)
            .expect("insert identity (migrates resident plaintext into the keyless vault)");

        let result = ctx
            .protect_identity_keys(identity_id, Secret::new("one-identity-password"), None)
            .expect("normal opt-in must succeed, not fail closed");
        match result {
            BackendTaskSuccessResult::IdentityKeysProtected {
                identity_id: got,
                count,
            } => {
                assert_eq!(got, identity_id, "result reports the same identity");
                assert_eq!(
                    count, 2,
                    "both keyless vault keys sealed; the wallet-derived key skipped, not rejected",
                );
            }
            other => panic!("expected IdentityKeysProtected, got {other:?}"),
        }

        if let Ok(backend) = ctx.wallet_backend() {
            backend.shutdown().await;
        }
    }

    /// Wiring guard: the fail-closed check must be PLUGGED INTO the
    /// protect path, not merely callable in isolation. Drive the real post-load
    /// protect logic (`protect_loaded_identity_keys`, which `protect_identity_keys`
    /// runs after `get_identity_by_id`) on a `qi` carrying resident plaintext and
    /// assert it returns `IdentityKeyProtectionIncomplete` — NOT
    /// `Ok(IdentityKeysProtected{count:0})`. Deleting the guard line makes this
    /// test fail: the seal then skips the vault-`Absent` keys and reports a false
    /// success.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn protect_loaded_identity_with_resident_plaintext_fails_closed() {
        use crate::app_dir::ensure_env_file;
        use crate::backend_task::TaskResult;
        use crate::context::connection_status::ConnectionStatus;
        use crate::database::test_helpers::create_database_at_path;
        use crate::utils::egui_mpsc::SenderAsync;
        use crate::utils::tasks::TaskManager;

        // Offline wired AppContext (backend wired so the post-guard seal path is
        // real — with the guard deleted it reaches the seal and returns the false
        // `count:0`, which is exactly what this test must catch).
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let data_dir = temp_dir.path().to_path_buf();
        ensure_env_file(&data_dir).expect("write .env");
        let db = Arc::new(create_database_at_path(&data_dir.join("data.db")).expect("db"));
        let app_kv = AppContext::open_app_kv(&data_dir).expect("app kv");
        let secret_store = AppContext::open_secret_store(&data_dir).expect("secret store");
        let ctx = AppContext::new(
            data_dir,
            Network::Testnet,
            db,
            Arc::new(TaskManager::new()),
            Arc::new(ConnectionStatus::new()),
            egui::Context::default(),
            app_kv,
            secret_store,
            crate::model::user_role::UserRoleCell::default(),
        )
        .expect("offline testnet AppContext::new");
        let (tx, _rx) = tokio::sync::mpsc::channel::<TaskResult>(32);
        let sender = SenderAsync::new(tx, ctx.egui_ctx().clone());
        ctx.ensure_wallet_backend(sender)
            .await
            .expect("wire wallet backend offline");

        // A loaded identity still carrying resident plaintext (the state an
        // incomplete startup migration leaves: `Clear`/`AlwaysClear` with an
        // `Absent` vault label). It is NOT stored in the vault, so the seal would
        // see only `Absent` and report a false success without the guard.
        let qi = qi_clear_pair_plus_wallet_derived();
        let err = ctx
            .protect_loaded_identity_keys(&qi, &Secret::new("one-identity-password"), None)
            .expect_err("resident plaintext must fail closed, not report count:0");
        assert!(
            matches!(err, TaskError::IdentityKeyProtectionIncomplete),
            "expected IdentityKeyProtectionIncomplete, got {err:?}"
        );

        if let Ok(backend) = ctx.wallet_backend() {
            backend.shutdown().await;
        }
    }

    /// Regression test: `protect_identity_keys` and `clear_network_database`
    /// both serialize on `identity_record_lock`, and whichever order runs, no
    /// vaulted identity key is orphaned after Clear Database completes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn protect_identity_keys_and_clear_database_leave_no_orphaned_key() {
        use crate::context::lock_probe::{LockProbe, LockSite};
        use crate::context::test_staging::stage_identity_with_vaulted_keys;
        use crate::wallet_backend::secret_seam::SecretScheme;

        const PW: &str = "one-identity-password";
        const REACH_LOCK_DEADLINE: std::time::Duration = std::time::Duration::from_secs(10);
        let target = PrivateKeyTarget::PrivateKeyOnMainIdentity;

        // Ordering 1: Clear Database runs before `protect_identity_keys`.
        // Hold `identity_record_lock` while spawning `protect_identity_keys` to
        // prove it blocks on the same lock before checking `get_identity_by_id`.
        {
            let secret_aa = crate::test_support::keys::secret_bytes();
            let secret_bb = crate::test_support::keys::secret_bytes();
            let staged = stage_identity_with_vaulted_keys(secret_aa, secret_bb).await;
            let ctx = &staged.ctx;

            ctx.clear_network_database()
                .await
                .expect("clear database before protect");
            let lock = ctx.identity_record_lock(staged.id);
            let guard = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let probe = LockProbe::new();
            let worker = {
                let ctx = Arc::clone(ctx);
                let probe = probe.clone();
                let id = staged.id;
                std::thread::spawn(move || {
                    let _attached = probe.attach();
                    ctx.protect_identity_keys(id, Secret::new(PW), None)
                })
            };
            let worker = probe.wait_for(LockSite::RecordRequest, worker, REACH_LOCK_DEADLINE);
            drop(guard);
            let err = worker
                .join()
                .expect("protect worker thread")
                .expect_err("protect must refuse once Clear removed the identity");
            assert!(
                matches!(err, TaskError::IdentityNotFoundLocally),
                "expected IdentityNotFoundLocally, got {err:?}",
            );

            let view = IdentityKeyView::new(&staged.store, staged.id.to_buffer());
            for key_id in [1, 2, 3] {
                assert_eq!(
                    view.scheme(&target, key_id).expect("vault scheme"),
                    SecretScheme::Absent,
                    "key {key_id} must remain absent after Clear + refused protect",
                );
            }
            ctx.wallet_backend()
                .expect("backend wired")
                .shutdown()
                .await;
        }

        // Ordering 2: `protect_identity_keys` seals first, then Clear runs.
        // Prove both sides acquire `identity_record_lock` on the same identity.
        {
            let secret_aa = crate::test_support::keys::secret_bytes();
            let secret_bb = crate::test_support::keys::secret_bytes();
            let staged = stage_identity_with_vaulted_keys(secret_aa, secret_bb).await;
            let ctx = &staged.ctx;

            let lock = ctx.identity_record_lock(staged.id);
            let guard = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let writer_probe = LockProbe::new();
            let writer = {
                let ctx = Arc::clone(ctx);
                let probe = writer_probe.clone();
                let id = staged.id;
                std::thread::spawn(move || {
                    let _attached = probe.attach();
                    ctx.protect_identity_keys(id, Secret::new(PW), None)
                })
            };
            let writer =
                writer_probe.wait_for(LockSite::RecordRequest, writer, REACH_LOCK_DEADLINE);
            drop(guard);
            writer
                .join()
                .expect("protect worker thread")
                .expect("protect succeeds before Clear");
            let view = IdentityKeyView::new(&staged.store, staged.id.to_buffer());
            assert_eq!(
                view.scheme(&target, 1).expect("vault scheme"),
                SecretScheme::Protected,
                "key 1 is sealed Tier-2 before Clear",
            );

            let guard = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let clear_probe = LockProbe::new();
            let handle = tokio::runtime::Handle::current();
            let clear = {
                let ctx = Arc::clone(ctx);
                let probe = clear_probe.clone();
                std::thread::spawn(move || {
                    let _attached = probe.attach();
                    handle.block_on(ctx.clear_network_database())
                })
            };
            let clear = clear_probe.wait_for(LockSite::RecordRequest, clear, REACH_LOCK_DEADLINE);
            drop(guard);
            clear
                .join()
                .expect("clear worker thread")
                .expect("clear database after protect");
            for key_id in [1, 2, 3] {
                assert_eq!(
                    view.scheme(&target, key_id).expect("vault scheme"),
                    SecretScheme::Absent,
                    "Clear must remove every protected key ({key_id})",
                );
            }
            ctx.wallet_backend()
                .expect("backend wired")
                .shutdown()
                .await;
        }
    }
}
