//! Identity Hub Tokens tab state: the selected identity's token rows, the
//! balance requests it waits on, and the list controls remembered per device.
//!
//! Renders nothing. Rows are derived from the token registry, the per-pair
//! dismissals and the upstream balance snapshot, all read through
//! `AppContext`; the derivation is cached for a few seconds because the
//! snapshot changes without telling the UI, and shared by `Arc` so a frame
//! never clones it.

use crate::app::AppAction;
use crate::backend_task::contract::ContractTask;
use crate::backend_task::error::TaskError;
use crate::backend_task::tokens::TokenTask;
use crate::backend_task::{BackendTask, BackendTaskContext, BackendTaskSuccessResult};
use crate::context::AppContext;
use crate::model::amount::{Amount, cmp_displayed_quantity};
use crate::model::qualified_identity::QualifiedIdentity;
use crate::model::spv_status::SpvStatus;
use crate::model::token::{
    IdentityTokenIdentifier, IdentityTokenMaybeBalanceWithActions, IdentityTokensViewPrefs,
    TokenListSort, get_available_token_actions_for_identity, is_recurring_distribution_recipient,
    once_per_identity_amount, token_display_name,
};
use crate::ui::components::confirmation_dialog::ConfirmationDialog;
use crate::ui::state::PendingRequest;
use crate::ui::state::pending_request::PendingRequests;
use dash_sdk::dpp::balances::credits::TokenAmount;
use dash_sdk::dpp::dashcore::Network;
use dash_sdk::dpp::data_contract::accessors::v0::DataContractV0Getters;
use dash_sdk::dpp::data_contract::associated_token::token_configuration::accessors::v0::TokenConfigurationV0Getters;
use dash_sdk::dpp::data_contract::associated_token::token_configuration::accessors::v1::TokenConfigurationV1Getters;
use dash_sdk::dpp::data_contract::associated_token::token_configuration_convention::accessors::v0::TokenConfigurationConventionV0Getters;
use dash_sdk::dpp::identity::accessors::IdentityGettersV0;
use dash_sdk::dpp::platform_value::string_encoding::Encoding;
use dash_sdk::platform::Identifier;
use std::borrow::Borrow;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// A balance refresh is due on arrival when the last one is older than this.
pub const ARRIVAL_REFRESH_AFTER: Duration = Duration::from_secs(2 * 60);

/// Derived rows are re-read from the snapshot after this long.
const ROWS_TTL: Duration = Duration::from_secs(5);

/// The filter and sort controls appear from this many rows.
pub const MANY_TOKENS_THRESHOLD: usize = 8;

/// A once-per-identity distribution as it concerns the selected identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OnceClaim {
    /// What every identity may claim once, in the token's smallest units.
    pub amount: TokenAmount,
    /// When this identity took its claim, as far as this device knows.
    pub claimed_at_ms: Option<u64>,
}

/// One tracked token of the selected identity: the shared model record plus
/// what only the hub shows.
#[derive(Debug, Clone, PartialEq)]
pub struct TokenRow {
    /// The token, its display name (sanitized registry name, also the balance
    /// unit), its balance when known, and the actions computed without the
    /// developer display override.
    pub token: IdentityTokenMaybeBalanceWithActions,
    /// The contract owner, who issued the token.
    pub issuer_id: Option<Identifier>,
    /// The identity issued the token (owns its contract).
    pub issued_by_me: bool,
    pub once_claim: Option<OnceClaim>,
    /// The identity is a recipient of a perpetual or pre-programmed distribution.
    pub recurring_recipient: bool,
    /// The identity holds an administrative permission on the token.
    pub has_admin_permission: bool,
    /// No balance is known and the last check that would have found one failed.
    pub check_failed: bool,
}

impl TokenRow {
    pub fn pair(&self) -> IdentityTokenIdentifier {
        IdentityTokenIdentifier {
            identity_id: self.token.identity_id,
            token_id: self.token.token_id,
        }
    }

    /// The display name, also used as the balance unit.
    pub fn name(&self) -> &str {
        &self.token.token_alias
    }

    /// `None` until the identity's balance of this token has been synced.
    pub fn balance(&self) -> Option<TokenAmount> {
        self.token.balance
    }

    /// Holders may send this token to another identity.
    pub fn transferable(&self) -> bool {
        self.token.token_config.is_transferable()
    }

    /// How many decimal places the token's amounts have.
    pub fn decimals(&self) -> u8 {
        self.token.token_config.conventions().decimals()
    }

    /// `value` in the token's decimals, with the name as unit.
    pub fn amount(&self, value: TokenAmount) -> Amount {
        self.token.amount_of(value)
    }

    /// The token ID as users copy and compare it.
    pub fn token_id_base58(&self) -> String {
        self.token.token_id.to_string(Encoding::Base58)
    }

    /// A once-per-identity claim that this device has not recorded as taken.
    pub fn open_once_claim(&self) -> Option<&OnceClaim> {
        self.once_claim
            .as_ref()
            .filter(|once| once.claimed_at_ms.is_none())
    }

    /// The identity holds some of this token.
    pub fn holds_some(&self) -> bool {
        self.token.balance.is_some_and(|balance| balance > 0)
    }

    /// The local date this identity took its once-per-identity claim, if it did.
    pub fn claimed_on_date(&self) -> Option<String> {
        let claimed_at_ms = self.once_claim.as_ref()?.claimed_at_ms?;
        crate::model::datetime::instant_from_unix_millis(claimed_at_ms)
            .map(crate::model::datetime::local_date)
    }

    /// Whether the name or ID contains `filter`, case-insensitively. An empty
    /// filter matches everything.
    pub fn matches_filter(&self, filter: &str) -> bool {
        let filter = filter.trim().to_lowercase();
        if filter.is_empty() {
            return true;
        }
        self.name().to_lowercase().contains(&filter)
            || self.token_id_base58().to_lowercase().contains(&filter)
    }
}

/// One status line per row; text first, colour only reinforces it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RowStatus {
    /// Nothing to say.
    None,
    /// The identity's balance of this token has not been synced yet.
    Checking,
    /// A successful refresh or check found no balance in the snapshot.
    NoBalanceFound,
    /// The last check that would have found a balance failed; none is known.
    CouldNotCheck,
    /// The identity has no signing key on this device.
    AddKey,
    /// A once-per-identity claim this identity may still take.
    CanClaimOnce(Amount),
    /// The once-per-identity claim was taken; the local date it happened.
    ClaimedOn(String),
    /// A perpetual or pre-programmed distribution this identity may claim.
    RewardsMayBeWaiting,
}

/// The status line for `row`. `view_only` says the identity cannot sign on
/// this device, which blocks Send and Claim alike.
pub fn row_status(row: &TokenRow, view_only: bool) -> RowStatus {
    if row.balance().is_none() {
        return if row.check_failed {
            RowStatus::CouldNotCheck
        } else {
            RowStatus::Checking
        };
    }
    reward_status(row, view_only)
}

/// The reward line shown under a balance-check line, which says nothing about
/// rewards: an unknown or absent balance does not hide a claim.
pub fn reward_beside_balance(
    row: &TokenRow,
    status: &RowStatus,
    view_only: bool,
) -> Option<RowStatus> {
    let balance_line = matches!(
        status,
        RowStatus::Checking | RowStatus::NoBalanceFound | RowStatus::CouldNotCheck
    );
    Some(reward_status(row, view_only)).filter(|reward| balance_line && *reward != RowStatus::None)
}

/// The row's reward or signing status, derived without its balance check.
fn reward_status(row: &TokenRow, view_only: bool) -> RowStatus {
    if view_only && (row.open_once_claim().is_some() || (row.holds_some() && row.transferable())) {
        return RowStatus::AddKey;
    }
    if let Some(once) = row.open_once_claim() {
        return RowStatus::CanClaimOnce(row.amount(once.amount));
    }
    // The scheduled distribution remains relevant after the once-per-identity claim.
    if row.recurring_recipient {
        return RowStatus::RewardsMayBeWaiting;
    }
    match row.claimed_on_date() {
        Some(date) => RowStatus::ClaimedOn(date),
        None => RowStatus::None,
    }
}

/// The order the list uses: the remembered sort applies only while its
/// control is shown, like the filter.
pub fn listed_sort(prefs: &IdentityTokensViewPrefs, filter_shown: bool) -> TokenListSort {
    if filter_shown {
        prefs.sort
    } else {
        TokenListSort::default()
    }
}

/// Order `rows` per `sort`. Zero balances always come last; unknown balances
/// sit between known ones and zeros, so a pending check never looks like a
/// zero. Ties break on name.
pub fn sort_rows<R: Borrow<TokenRow>>(rows: &mut [R], sort: TokenListSort) {
    rows.sort_by(|a, b| {
        let (a, b) = (a.borrow(), b.borrow());
        let by_name = || a.name().to_lowercase().cmp(&b.name().to_lowercase());
        let by_balance = || balance_order(b, a);
        match sort {
            TokenListSort::ClaimableFirst => b
                .open_once_claim()
                .is_some()
                .cmp(&a.open_once_claim().is_some())
                .then_with(by_balance)
                .then_with(by_name),
            TokenListSort::BalanceHighToLow => by_balance().then_with(by_name),
            TokenListSort::NameAToZ => by_name(),
        }
    });
}

/// Known positive balance above unknown above zero; positives compare by
/// the quantity shown, whatever each token's decimals.
fn balance_order(a: &TokenRow, b: &TokenRow) -> std::cmp::Ordering {
    let bucket = |row: &TokenRow| match row.balance() {
        Some(0) => 0,
        None => 1,
        Some(_) => 2,
    };
    bucket(a)
        .cmp(&bucket(b))
        .then_with(|| match (a.balance(), b.balance()) {
            (Some(x), Some(y)) => cmp_displayed_quantity(x, a.decimals(), y, b.decimals()),
            _ => std::cmp::Ordering::Equal,
        })
}

/// Whether the filter box and sort control are shown for a list of `rows`
/// tokens; below that the list is short enough to scan.
pub fn filter_shown(rows: usize) -> bool {
    rows >= MANY_TOKENS_THRESHOLD
}

/// Whether `row` stays listed under the current controls. The hide-zero
/// control hides only a fetched zero, never an unknown balance. The
/// remembered filter applies only while its box is shown, so a filter typed
/// on a long list never hides rows the user has no control to clear.
pub fn row_is_listed(row: &TokenRow, prefs: &IdentityTokensViewPrefs, filter_shown: bool) -> bool {
    if prefs.hide_zero_balances && row.balance() == Some(0) {
        return false;
    }
    !filter_shown || row.matches_filter(&prefs.filter)
}

/// Whether Home shows its Tokens card: only when the identity holds a token
/// or has something to claim; a view-only identity can claim nothing.
pub fn home_card_shows(rows: &[TokenRow], view_only: bool) -> bool {
    rows.iter()
        .any(|row| row.holds_some() || (!view_only && row.open_once_claim().is_some()))
}

/// Whether an arrival refresh is due: on arrival, when no refresh finished
/// within [`ARRIVAL_REFRESH_AFTER`].
pub fn arrival_refresh_due(arriving: bool, now_ms: u64, last_refreshed_at_ms: Option<u64>) -> bool {
    arriving
        && last_refreshed_at_ms.is_none_or(|last| {
            now_ms.saturating_sub(last) >= ARRIVAL_REFRESH_AFTER.as_millis() as u64
        })
}

/// Why the last balance refresh the hub asked for failed: the error's own
/// message, the text its default banner shows too.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefreshFailure {
    message: String,
    unread: Option<BTreeSet<Identifier>>,
}

impl RefreshFailure {
    fn from_error(error: &TaskError) -> Self {
        Self {
            message: error.to_string(),
            unread: match error {
                TaskError::TokenBalancesNotChecked { identities, .. } => {
                    Some(identities.iter().copied().collect())
                }
                _ => None,
            },
        }
    }

    fn affects(&self, identity: Option<Identifier>) -> bool {
        self.unread
            .as_ref()
            .is_none_or(|unread| identity.is_some_and(|id| unread.contains(&id)))
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

/// The outcome of an explicit pair check, used only for status text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PairCheckResult {
    Succeeded,
    Failed,
}

/// What the Tokens tab shows and waits on for the selected identity.
#[derive(Default)]
pub struct IdentityTokensState {
    owner: Option<(Network, Identifier)>,
    rows: Arc<[TokenRow]>,
    rows_read_at: Option<Instant>,
    /// Tokens exist in the registry even when every row is dismissed.
    registry_has_tokens: bool,
    /// The last read of the rows failed; the rows shown are the last good
    /// ones, if any. Cleared by the next successful read.
    row_load_error: Option<TaskError>,
    /// Outcomes of explicit checks; full refreshes use their timestamp instead.
    pair_check_results: BTreeMap<IdentityTokenIdentifier, PairCheckResult>,
    /// The full refresh that this tab dispatched.
    refresh: PendingRequest,
    pair_checks: PendingRequests<IdentityTokenIdentifier>,
    stop_tracking: PendingRequests<IdentityTokenIdentifier>,
    track_again: PendingRequest<Vec<IdentityTokenIdentifier>>,
    /// A "track again" refused while a refresh ran, to send once it ends.
    track_again_owed: Option<Vec<IdentityTokenIdentifier>>,
    /// A check refused while a refresh ran; a refresh is owed once it ends.
    retry_owed: bool,
    /// Last completed balance read per identity, including partial passes.
    refreshed_at: BTreeMap<Identifier, u64>,
    refresh_failure: Option<RefreshFailure>,
    arriving: bool,
    /// The contract this tab is fetching for a token with missing issuer details.
    contract_reload: PendingRequest<Identifier>,
    /// The last requested contract the app could not reload.
    failed_contract_reload: Option<Identifier>,
    prefs: Option<IdentityTokensViewPrefs>,
    /// The list controls changed since they were last written to the device.
    prefs_dirty: bool,
    /// The Stop tracking confirmation, with the pair it is about.
    pub stop_tracking_dialog: Option<(ConfirmationDialog, IdentityTokenIdentifier)>,
    /// The token whose detail page is open instead of the list.
    pub detail: Option<IdentityTokenIdentifier>,
    /// The refresh error banner was dismissed; rows keep their stale time.
    pub failure_dismissed: bool,
}

/// What the arrival rule asks for on a frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Arrival {
    /// Balances are fresh enough; the arrival is spent.
    NotDue,
    /// A refresh is wanted but cannot go out yet; the arrival stays owed.
    Owed,
    /// Refresh now.
    Due,
}

impl IdentityTokensState {
    /// Drop what belongs to the previous identity: its rows, failed checks
    /// and open dialogs. Everything app-wide survives — device preferences,
    /// the in-flight requests (so a late answer is still this tab's), and the
    /// time of the last refresh with the identities it covered.
    pub fn reset_for_identity_change(&mut self) {
        *self = Self {
            prefs: self.prefs.take(),
            prefs_dirty: self.prefs_dirty,
            refresh: std::mem::take(&mut self.refresh),
            pair_checks: std::mem::take(&mut self.pair_checks),
            stop_tracking: std::mem::take(&mut self.stop_tracking),
            track_again: std::mem::take(&mut self.track_again),
            contract_reload: std::mem::take(&mut self.contract_reload),
            failed_contract_reload: self.failed_contract_reload,
            // Owed pairs belong to the previous identity; its next visit
            // offers "track again" anew.
            track_again_owed: None,
            retry_owed: self.retry_owed,
            refreshed_at: std::mem::take(&mut self.refreshed_at),
            refresh_failure: self.refresh_failure.take(),
            failure_dismissed: self.failure_dismissed,
            arriving: true,
            ..Self::default()
        };
    }

    /// Bind the rows to the identity on screen, dropping another identity's.
    /// List controls not yet written are written to the device first, so a
    /// switch never loses them.
    fn reconcile_owner(&mut self, app_context: &AppContext, identity: &QualifiedIdentity) {
        let owner = Some((identity.network, identity.identity.id()));
        if self.owner != owner {
            self.save_prefs(app_context);
            self.reset_for_identity_change();
            self.owner = owner;
        }
    }

    /// The hub was just shown: re-read the rows and apply the arrival rule.
    pub fn arrive(&mut self) {
        self.arriving = true;
        self.invalidate_rows();
    }

    /// Re-read the rows on the next frame.
    pub fn invalidate_rows(&mut self) {
        self.rows_read_at = None;
    }

    /// The identity's rows, re-read when stale or invalidated. Cheap to clone.
    pub fn rows(
        &mut self,
        app_context: &AppContext,
        identity: &QualifiedIdentity,
    ) -> Arc<[TokenRow]> {
        self.reconcile_owner(app_context, identity);
        let stale = self
            .rows_read_at
            .is_none_or(|read_at| read_at.elapsed() >= ROWS_TTL);
        if stale {
            self.reread_rows(app_context, identity);
        }
        Arc::clone(&self.rows)
    }

    fn reread_rows(&mut self, app_context: &AppContext, identity: &QualifiedIdentity) {
        match self.read_rows(app_context, identity) {
            Ok((rows, registry_has_tokens)) => {
                self.rows = rows.into();
                self.registry_has_tokens = registry_has_tokens;
                self.row_load_error = None;
            }
            Err(error) => {
                tracing::warn!(
                    error = ?error,
                    "Could not read the identity's token rows; keeping the ones shown"
                );
                self.row_load_error = Some(error);
            }
        }
        self.rows_read_at = Some(Instant::now());
    }

    fn read_rows(
        &self,
        app_context: &AppContext,
        identity: &QualifiedIdentity,
    ) -> Result<(Vec<TokenRow>, bool), TaskError> {
        let identity_id = identity.identity.id();
        let registry = app_context.get_all_known_tokens()?;
        let registry_has_tokens = !registry.is_empty();
        let dismissed = app_context.untracked_token_balances()?;
        let balances = app_context.token_balances_view()?;
        let mut rows = Vec::with_capacity(registry.len());
        for (token_id, token) in registry {
            let pair = IdentityTokenIdentifier {
                identity_id,
                token_id,
            };
            if dismissed.contains(&pair) {
                continue;
            }
            let balance = balances.get(&identity_id, &token_id);
            let config = &token.token_configuration;
            let contract = app_context.get_unqualified_contract_by_id(&token.data_contract_id)?;
            let actions = contract
                .as_ref()
                .map(|contract| {
                    get_available_token_actions_for_identity(
                        balance, identity, config, contract, false, None,
                    )
                })
                .unwrap_or_default();
            let once_claim = match once_per_identity_amount(config) {
                Some(amount) => Some(OnceClaim {
                    amount,
                    claimed_at_ms: app_context
                        .once_per_identity_claimed_at(&token_id, &identity_id)?,
                }),
                None => None,
            };
            let issuer_id = contract.as_ref().map(|contract| contract.owner_id());
            let recurring_recipient =
                is_recurring_distribution_recipient(config, issuer_id, identity);
            rows.push(TokenRow {
                issuer_id,
                issued_by_me: issuer_id == Some(identity_id),
                has_admin_permission: actions.has_admin_permission(),
                check_failed: balance.is_none() && self.check_failed_for(pair),
                once_claim,
                recurring_recipient,
                token: IdentityTokenMaybeBalanceWithActions {
                    token_id,
                    token_alias: token_display_name(&token.token_name, &token_id),
                    token_config: token.token_configuration,
                    identity_id,
                    identity_name: None,
                    balance,
                    estimated_unclaimed_rewards: None,
                    data_contract_id: token.data_contract_id,
                    token_position: token.token_position,
                    available_actions: actions,
                },
            });
        }
        Ok((rows, registry_has_tokens))
    }

    /// Whether the last check that would have found `pair`'s balance failed.
    /// The pair's own last check, when it had one, outranks the last full
    /// refresh.
    fn check_failed_for(&self, pair: IdentityTokenIdentifier) -> bool {
        match self.pair_check_results.get(&pair) {
            Some(result) => *result == PairCheckResult::Failed,
            None => self
                .refresh_failure
                .as_ref()
                .is_some_and(|failure| failure.affects(Some(pair.identity_id))),
        }
    }

    /// Why the last read of the rows failed, until a read succeeds. The rows
    /// are re-read on their usual schedule, which paces the retries.
    pub fn row_load_error(&self) -> Option<&TaskError> {
        self.row_load_error.as_ref()
    }

    /// The identity whose rows were last read tracks at least one token.
    pub fn tracks_tokens(&self) -> bool {
        !self.rows.is_empty()
    }

    /// Tokens are known on this device, whether or not this identity tracks them.
    pub fn registry_has_tokens(&self) -> bool {
        self.registry_has_tokens
    }

    /// The open detail's cached name, without reading the identity roster or registry.
    pub fn detail_name(&self, selected_identity: Identifier) -> Option<&str> {
        let pair = self.detail?;
        if selected_identity != pair.identity_id {
            return None;
        }
        self.rows
            .iter()
            .find(|row| row.pair() == pair)
            .map(TokenRow::name)
    }

    /// The list controls, read from the device on first use.
    pub fn prefs(&mut self, app_context: &AppContext) -> &IdentityTokensViewPrefs {
        self.prefs
            .get_or_insert_with(|| app_context.identity_tokens_view_prefs())
    }

    /// Change the list controls for this session; [`save_prefs`](Self::save_prefs)
    /// writes them to the device. The tab saves when a control changes, the
    /// hub when the tab is left, and the state itself when the identity changes.
    pub fn edit_prefs(&mut self, mut prefs: IdentityTokensViewPrefs) {
        prefs.clamp_filter();
        if self.prefs.as_ref() != Some(&prefs) {
            self.prefs = Some(prefs);
            self.prefs_dirty = true;
        }
    }

    /// Remember the list controls on this device, if they changed.
    pub fn save_prefs(&mut self, app_context: &AppContext) {
        if !self.prefs_dirty {
            return;
        }
        let Some(prefs) = &self.prefs else {
            return;
        };
        if let Err(error) = app_context.save_identity_tokens_view_prefs(prefs) {
            tracing::warn!(
                error = ?error,
                "Could not save the Identity Hub token list preferences; keeping them for this session"
            );
        }
        self.prefs_dirty = false;
    }

    /// When the selected identity's balances were last refreshed (Unix ms).
    pub fn last_refreshed_at_ms(&self) -> Option<u64> {
        self.owner
            .and_then(|(_, identity)| self.refreshed_at_ms_for(identity))
    }

    /// Whether the selected identity's last refresh failed, even after dismissal.
    pub fn last_refresh_failed(&self) -> bool {
        self.refresh_failure
            .as_ref()
            .is_some_and(|failure| failure.affects(self.owner.map(|(_, id)| id)))
    }

    /// Why the last refresh failed, until the next success or dismissal.
    pub fn refresh_failure(&self) -> Option<&RefreshFailure> {
        self.refresh_failure
            .as_ref()
            .filter(|_| !self.failure_dismissed && self.last_refresh_failed())
    }

    /// This tab is waiting on a refresh it asked for.
    pub fn refresh_pending(&self) -> bool {
        self.refresh.is_pending() || self.track_again.is_pending()
    }

    /// A balance refresh is running, here or anywhere else in the app.
    pub fn refreshing(&self, app_context: &AppContext) -> bool {
        self.refresh_pending() || app_context.token_balance_refresh_in_flight()
    }

    /// Whether the first-load line shows: every balance is still unknown, a
    /// refresh has never finished, one is running, and nothing has failed.
    /// A failed or impossible refresh shows its own message instead.
    pub fn first_load_shown(&self, rows: &[TokenRow], refreshing: bool) -> bool {
        self.last_refreshed_at_ms().is_none()
            && !rows.is_empty()
            && rows.iter().all(|row| row.balance().is_none())
            && refreshing
            && self.refresh_failure().is_none()
    }

    /// Resolve status each frame so an in-flight refresh never uses cached status.
    pub fn row_status(
        &self,
        app_context: &AppContext,
        row: &TokenRow,
        view_only: bool,
    ) -> RowStatus {
        // A check of this very pair is under way: an earlier failure is
        // kept for when it settles, but the row says it is checking.
        if row.balance().is_none() && self.pair_check_pending(&row.pair()) {
            return RowStatus::Checking;
        }
        let status = row_status(row, view_only);
        if status == RowStatus::Checking
            && !self.refresh.is_pending()
            && !app_context.token_balance_refresh_covers(&row.pair())
            && (self.refreshed_at_ms_for(row.token.identity_id).is_some()
                || self.pair_check_results.get(&row.pair()) == Some(&PairCheckResult::Succeeded))
        {
            // TODO(platform-wallet): report explicit zero balances for tokens never held.
            return RowStatus::NoBalanceFound;
        }
        status
    }

    /// A pair check or "track again" covering `pair` is outstanding.
    pub(crate) fn pair_check_pending(&self, pair: &IdentityTokenIdentifier) -> bool {
        self.pair_checks.is_pending_for(pair)
            || self
                .track_again
                .subject()
                .is_some_and(|pairs| pairs.contains(pair))
    }

    /// Cached data changed under a task of any screen: re-read the rows on
    /// the next frame when they may be affected. Token balances and the
    /// identities that own them both feed the rows.
    pub fn cached_data_changed(&mut self, domain: crate::backend_task::CacheDomain) {
        use crate::backend_task::CacheDomain;
        if matches!(
            domain,
            CacheDomain::Tokens | CacheDomain::Identities | CacheDomain::All
        ) {
            self.invalidate_rows();
        }
    }

    /// Proof-verifying reads sent before the masternode list is synced fail
    /// and get the queried nodes banned, so no network read goes out before.
    /// A disconnect clears masternode readiness only after its teardown ends,
    /// so no read goes out while the connection stops either.
    pub fn can_read(app_context: &AppContext) -> bool {
        let status = app_context.connection_status();
        status.masternodes_ready()
            && matches!(
                status.spv_status(),
                SpvStatus::Starting | SpvStatus::Syncing | SpvStatus::Running
            )
    }

    /// The arrival rule for this frame. A refresh owed after an in-flight
    /// refusal counts like an arrival.
    fn arrival(&self, now_ms: u64, synced: bool, refresh_running: bool) -> Arrival {
        // A successful local read can prove there is nothing to refresh. A row
        // removed optimistically by Stop tracking is still awaiting confirmation.
        let known_empty = self.rows_read_at.is_some()
            && self.row_load_error.is_none()
            && self.rows.is_empty()
            && !self.stop_tracking.is_pending();
        let wanted = self.retry_owed
            || self.track_again_owed.is_some()
            || (!known_empty
                && arrival_refresh_due(self.arriving, now_ms, self.last_refreshed_at_ms()));
        if !wanted {
            return Arrival::NotDue;
        }
        // A refresh already running, here or on another screen, reports when
        // it ends; an unsynced network cannot be asked yet.
        if !synced || refresh_running {
            return Arrival::Owed;
        }
        Arrival::Due
    }

    /// The arrival refresh, when due. Claims the hub's dispatch slot, so the
    /// caller asks only on a frame nothing else produced an action.
    pub fn load_action(&mut self, app_context: &AppContext, now_ms: u64) -> AppAction {
        let refresh_running = self.refreshing(app_context);
        match self.arrival(now_ms, Self::can_read(app_context), refresh_running) {
            Arrival::NotDue => {
                self.arriving = false;
                AppAction::None
            }
            Arrival::Owed => AppAction::None,
            Arrival::Due => self.dispatch_due_arrival(app_context),
        }
    }

    fn dispatch_due_arrival(&mut self, app_context: &AppContext) -> AppAction {
        self.arriving = false;
        self.retry_owed = false;
        match self.track_again_owed.take() {
            Some(pairs) => self.dispatch_track_again(pairs),
            None => {
                let action = self.refresh_action(app_context);
                self.retry_owed = matches!(action, AppAction::None);
                action
            }
        }
    }

    /// Ask for a balance refresh now, unless the network is not synced or one
    /// is already running anywhere in the app — the guard is shared with My
    /// Tokens.
    pub fn refresh_action(&mut self, app_context: &AppContext) -> AppAction {
        if !Self::can_read(app_context) || self.refreshing(app_context) {
            return AppAction::None;
        }
        self.failure_dismissed = false;
        self.dispatch_refresh()
    }

    fn dispatch_refresh(&mut self) -> AppAction {
        self.refresh.dispatch(BackendTask::TokenTask(Box::new(
            TokenTask::QueryMyTokenBalances,
        )))
    }

    /// When a full refresh covering `identity_id` last succeeded.
    fn refreshed_at_ms_for(&self, identity_id: Identifier) -> Option<u64> {
        self.refreshed_at.get(&identity_id).copied()
    }

    /// Check one pair's balance now; also tracks the pair again. Waits for the
    /// masternode list and for the app-wide refresh guard like every other
    /// network read.
    pub fn check_pair_action(
        &mut self,
        app_context: &AppContext,
        pair: IdentityTokenIdentifier,
    ) -> AppAction {
        if !Self::can_read(app_context)
            || self.refreshing(app_context)
            || self.pair_check_pending(&pair)
        {
            return AppAction::None;
        }
        self.dispatch_pair_check(pair)
    }

    fn dispatch_pair_check(&mut self, pair: IdentityTokenIdentifier) -> AppAction {
        self.invalidate_rows();
        self.pair_checks.dispatch_with(
            BackendTask::TokenTask(Box::new(TokenTask::TrackTokenBalancesAgain(vec![pair]))),
            pair,
        )
    }

    /// Stop tracking `pair` for this identity; its row leaves at once.
    pub fn stop_tracking_action(&mut self, pair: IdentityTokenIdentifier) -> AppAction {
        self.rows = self
            .rows
            .iter()
            .filter(|row| row.pair() != pair)
            .cloned()
            .collect();
        if self.detail == Some(pair) {
            self.detail = None;
        }
        self.stop_tracking.dispatch_with(
            BackendTask::TokenTask(Box::new(TokenTask::StopTrackingTokenBalance(pair))),
            pair,
        )
    }

    /// Track every dismissed token of `identity` again, in one request this
    /// tab waits on. Waits for the masternode list and the refresh guard like
    /// every network read. Fails, sending nothing, when the dismissed tokens
    /// cannot be read; the caller reports that, since no request will.
    pub fn track_again_action(
        &mut self,
        app_context: &AppContext,
        identity: &QualifiedIdentity,
    ) -> Result<AppAction, TaskError> {
        if !Self::can_read(app_context) || self.refreshing(app_context) {
            return Ok(AppAction::None);
        }
        let identity_id = identity.identity.id();
        let dismissed = app_context.untracked_token_balances()?;
        let pairs: Vec<IdentityTokenIdentifier> = dismissed
            .into_iter()
            .filter(|pair| pair.identity_id == identity_id)
            .collect();
        if pairs.is_empty() {
            return Ok(AppAction::None);
        }
        self.failure_dismissed = false;
        Ok(self.dispatch_track_again(pairs))
    }

    fn dispatch_track_again(&mut self, pairs: Vec<IdentityTokenIdentifier>) -> AppAction {
        self.invalidate_rows();
        self.track_again.dispatch_with(
            BackendTask::TokenTask(Box::new(TokenTask::TrackTokenBalancesAgain(pairs.clone()))),
            pairs,
        )
    }

    /// Ask for the owning contract so its issuer and administrative rules can be shown.
    pub fn reload_contract_action(
        &mut self,
        app_context: &AppContext,
        contract_id: Identifier,
    ) -> AppAction {
        if !Self::can_read(app_context) || self.contract_reload.is_pending() {
            return AppAction::None;
        }
        self.failed_contract_reload = None;
        self.contract_reload.dispatch_on_with(
            BackendTask::ContractTask(Box::new(ContractTask::FetchContracts(vec![contract_id]))),
            app_context.network,
            contract_id,
        )
    }

    /// The contract whose reload is still waiting for an answer.
    pub fn reloading_contract(&self) -> Option<Identifier> {
        self.contract_reload.subject().copied()
    }

    /// Whether the last request to restore these details failed.
    pub fn contract_reload_failed(&self, contract_id: Identifier) -> bool {
        self.failed_contract_reload == Some(contract_id)
    }

    /// Settle a result of this tab's requests. Returns whether it was one.
    pub fn record_result(
        &mut self,
        context: &BackendTaskContext,
        result: &BackendTaskSuccessResult,
        now_ms: u64,
    ) -> bool {
        if let Some(contract_id) = self.contract_reload.settle(context) {
            if matches!(result, BackendTaskSuccessResult::FetchedContracts(contracts)
                if contracts.iter().flatten().any(|contract| contract.id() == contract_id))
            {
                self.invalidate_rows();
            } else {
                self.failed_contract_reload = Some(contract_id);
            }
            return true;
        }
        // Only the full refresh fetched every identity's balances; "track
        // again" refreshed the selected identity's watch set alone.
        if self.refresh.settle(context).is_some() {
            if let BackendTaskSuccessResult::FetchedTokenBalances { read_identities } = result {
                self.note_full_refresh(now_ms, read_identities.clone());
            }
            self.invalidate_rows();
            return true;
        }
        if let Some(pairs) = self.track_again.settle(context) {
            for pair in &pairs {
                self.pair_check_results.remove(pair);
            }
            if matches!(
                result,
                BackendTaskSuccessResult::FetchedTokenBalances { .. }
            ) {
                self.pair_check_results.extend(
                    pairs
                        .into_iter()
                        .map(|pair| (pair, PairCheckResult::Succeeded)),
                );
            }
            self.invalidate_rows();
            return true;
        }
        if let Some(pair) = self.pair_checks.settle(context) {
            self.pair_check_results.remove(&pair);
            if matches!(
                result,
                BackendTaskSuccessResult::FetchedTokenBalances { .. }
            ) {
                self.pair_check_results
                    .insert(pair, PairCheckResult::Succeeded);
            }
            self.invalidate_rows();
            return true;
        }
        if self.stop_tracking.settle(context).is_some() {
            self.invalidate_rows();
            return true;
        }
        false
    }

    /// Every balance of the identities in `covers` was fetched just now, by
    /// this tab or another screen; their failed pair checks are answered.
    fn note_full_refresh(&mut self, now_ms: u64, covers: Vec<Identifier>) {
        self.refreshed_at = covers.into_iter().map(|id| (id, now_ms)).collect();
        self.pair_check_results.retain(|pair, result| {
            *result != PairCheckResult::Failed || !self.refreshed_at.contains_key(&pair.identity_id)
        });
        self.refresh_failure = None;
        self.retry_owed = false;
    }

    /// Note a failure of this tab's requests. A refresh already running
    /// elsewhere, or a read held back until the network has synced, is not a
    /// failure: the request is owed again once it can go out, and no banner
    /// shows. A full refresh that read this identity counts though it could
    /// not read others. Anything else is shown inline, with the default
    /// banner's own text.
    pub fn record_error(&mut self, context: &BackendTaskContext, error: &TaskError, now_ms: u64) {
        if let Some(contract_id) = self.contract_reload.settle(context) {
            self.failed_contract_reload = Some(contract_id);
            return;
        }
        let in_progress = Self::is_deferred_balance_read(error);
        if let Some(mut pairs) = self.track_again.settle(context) {
            if in_progress {
                pairs.retain(|pair| self.owner.is_some_and(|(_, id)| id == pair.identity_id));
                self.track_again_owed = (!pairs.is_empty()).then_some(pairs);
            } else {
                // Only the selected identity's pairs were refreshed: mark
                // those, never every identity's unknown balances.
                tracing::warn!(
                    error = ?error,
                    "Tracking token balances again for the Identity Hub failed"
                );
                self.pair_check_results.extend(
                    pairs
                        .into_iter()
                        .map(|pair| (pair, PairCheckResult::Failed)),
                );
            }
            self.invalidate_rows();
            return;
        }
        // Partial full-refresh results describe every identity read, even when
        // another screen owns the request. Pair and re-tracking results do not.
        let observed_partial = matches!(error, TaskError::TokenBalancesNotChecked { .. })
            && matches!(
                context.operation(),
                BackendTaskContext::TokenBalanceRefresh
                    | BackendTaskContext::TokenBalanceRefreshAfterOperation
            );
        if self.refresh.settle(context).is_some() || observed_partial {
            if in_progress {
                self.retry_owed = true;
            } else {
                self.note_full_refresh_failed(error);
                if let TaskError::TokenBalancesNotChecked {
                    read_identities, ..
                } = error
                {
                    self.refreshed_at
                        .extend(read_identities.iter().map(|id| (*id, now_ms)));
                }
            }
            self.invalidate_rows();
            return;
        }
        if let Some(pair) = self.pair_checks.settle(context) {
            if in_progress {
                self.retry_owed = true;
            } else {
                tracing::warn!(
                    error = ?error,
                    token = %pair.token_id,
                    "Checking one token balance for the Identity Hub failed"
                );
                self.pair_check_results
                    .insert(pair, PairCheckResult::Failed);
                self.invalidate_rows();
            }
            return;
        }
        if self.stop_tracking.settle(context).is_some() {
            // The row left optimistically; put it back with the default banner.
            self.invalidate_rows();
        }
    }

    fn note_full_refresh_failed(&mut self, error: &TaskError) {
        tracing::warn!(error = ?error, "The Identity Hub token balance refresh failed");
        self.refresh_failure = Some(RefreshFailure::from_error(error));
        self.failure_dismissed = false;
        // The failed refresh is the latest check of every pair; an earlier
        // pair outcome must not outrank it.
        self.pair_check_results.clear();
    }

    /// Whether this exact balance request needs to wait and retry quietly.
    pub fn should_suppress_error(&self, context: &BackendTaskContext, error: &TaskError) -> bool {
        Self::is_deferred_balance_read(error)
            && (self.refresh.owns(context)
                || self.pair_checks.owns(context)
                || self.track_again.owns(context))
    }

    fn is_deferred_balance_read(error: &TaskError) -> bool {
        matches!(
            error,
            TaskError::TokenBalanceRefreshInProgress | TaskError::MasternodeListSyncPending
        )
    }

    /// Another screen's full refresh satisfies the arrival rule for the
    /// identities in `covers`, as reported by the backend read.
    pub fn balances_refreshed_elsewhere(&mut self, now_ms: u64, covers: Vec<Identifier>) {
        self.note_full_refresh(now_ms, covers);
        self.invalidate_rows();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::token::IdentityTokenAvailableActions;
    use dash_sdk::dpp::data_contract::TokenConfiguration;
    use dash_sdk::dpp::data_contract::associated_token::token_configuration::accessors::v1::TokenConfigurationV1Setters;
    use dash_sdk::dpp::data_contract::associated_token::token_configuration::v0::TokenConfigurationV0;

    fn row(name: &str, balance: Option<TokenAmount>) -> TokenRow {
        TokenRow {
            token: IdentityTokenMaybeBalanceWithActions {
                token_id: Identifier::from([name.len() as u8; 32]),
                token_alias: name.into(),
                token_config: TokenConfiguration::V0(
                    TokenConfigurationV0::default_most_restrictive(),
                ),
                identity_id: Identifier::from([1; 32]),
                identity_name: None,
                balance,
                estimated_unclaimed_rewards: None,
                data_contract_id: Identifier::from([9; 32]),
                token_position: 0,
                available_actions: IdentityTokenAvailableActions::default(),
            },
            issuer_id: Some(Identifier::from([8; 32])),
            issued_by_me: false,
            once_claim: None,
            recurring_recipient: false,
            has_admin_permission: false,
            check_failed: false,
        }
    }

    /// A row a perpetual or pre-programmed distribution pays.
    fn with_recurring_rewards(mut row: TokenRow) -> TokenRow {
        row.token.available_actions.can_claim = true;
        row.recurring_recipient = true;
        row
    }

    /// A row with only a once-per-identity distribution, taken or not.
    fn once_only(mut row: TokenRow, claimed_at_ms: Option<u64>) -> TokenRow {
        row.token.available_actions.can_claim = true;
        row.once_claim = Some(OnceClaim {
            amount: 100,
            claimed_at_ms,
        });
        row
    }

    /// A state showing the identity the tests' rows belong to.
    fn owned_state() -> IdentityTokensState {
        IdentityTokensState {
            owner: Some((Network::Testnet, Identifier::from([1; 32]))),
            ..Default::default()
        }
    }

    /// Every identity the tests' rows belong to, as a refresh roster.
    fn everyone() -> Vec<Identifier> {
        vec![Identifier::from([1; 32]), Identifier::from([2; 32])]
    }

    fn names(rows: &[TokenRow]) -> Vec<&str> {
        rows.iter().map(TokenRow::name).collect()
    }

    fn dispatched(action: AppAction) -> BackendTaskContext {
        match action {
            AppAction::BackendTaskWithContext { context, .. } => context,
            other => panic!("expected a dispatch with its own context, got {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_successful_pair_check_changes_only_its_status_without_a_full_refresh() {
        let dir = tempfile::tempdir().unwrap();
        let context = crate::context::test_support::wired_test_app_context(dir.path()).await;
        let mut state = IdentityTokensState::default();
        let token = row("T", None);
        let other = row("Other", None);
        assert_eq!(
            state.row_status(&context, &token, false),
            RowStatus::Checking
        );
        let request = dispatched(state.dispatch_pair_check(token.pair()));
        assert_eq!(
            state.row_status(&context, &token, false),
            RowStatus::Checking
        );
        state.record_result(
            &request,
            &BackendTaskSuccessResult::FetchedTokenBalances {
                read_identities: vec![],
            },
            1,
        );
        assert_eq!(state.last_refreshed_at_ms(), None);
        assert_eq!(
            state.row_status(&context, &token, false),
            RowStatus::NoBalanceFound
        );
        assert_eq!(
            state.row_status(&context, &other, false),
            RowStatus::Checking
        );
        assert_eq!(token.balance(), None);

        let request = dispatched(state.dispatch_pair_check(token.pair()));
        assert_eq!(
            state.row_status(&context, &token, false),
            RowStatus::Checking
        );
        state.record_result(
            &request,
            &BackendTaskSuccessResult::FetchedTokenBalances {
                read_identities: vec![],
            },
            2,
        );
        assert_eq!(
            state.row_status(&context, &token, false),
            RowStatus::NoBalanceFound
        );
        let _ = state.dispatch_track_again(vec![token.pair()]);
        assert_eq!(
            state.row_status(&context, &token, false),
            RowStatus::Checking
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_successful_external_refresh_changes_absent_status_but_failure_still_wins() {
        let dir = tempfile::tempdir().unwrap();
        let context = crate::context::test_support::wired_test_app_context(dir.path()).await;
        let mut state = IdentityTokensState::default();
        let mut token = row("T", None);
        state.balances_refreshed_elsewhere(1, everyone());
        assert_eq!(
            state.row_status(&context, &token, false),
            RowStatus::NoBalanceFound
        );
        let _ = state.dispatch_refresh();
        assert_eq!(
            state.row_status(&context, &token, false),
            RowStatus::Checking
        );
        token.check_failed = true;
        assert_eq!(
            state.row_status(&context, &token, false),
            RowStatus::CouldNotCheck
        );
    }

    #[test]
    fn a_repeat_refresh_never_shows_first_load_copy() {
        let mut state = owned_state();
        let rows = [row("T", None)];
        assert!(state.first_load_shown(&rows, true));
        state.balances_refreshed_elsewhere(1, everyone());
        let _ = state.dispatch_refresh();
        assert!(!state.first_load_shown(&rows, true));
    }

    #[test]
    fn a_late_track_again_refusal_never_retries_another_identity() {
        for error in [
            TaskError::TokenBalanceRefreshInProgress,
            TaskError::MasternodeListSyncPending,
        ] {
            let pair = row("T", None).pair();
            let mut state = IdentityTokensState {
                owner: Some((Network::Testnet, pair.identity_id)),
                ..Default::default()
            };
            state.balances_refreshed_elsewhere(1_000, everyone());
            let request = dispatched(state.dispatch_track_again(vec![pair]));
            state.reset_for_identity_change();
            state.owner = Some((Network::Testnet, Identifier::from([2; 32])));
            assert!(state.should_suppress_error(&request, &error));
            state.record_error(&request, &error, 0);
            assert!(!state.track_again.is_pending());
            assert_eq!(state.track_again_owed, None);
            assert_eq!(state.arrival(1_001, true, false), Arrival::NotDue);
        }
    }

    #[test]
    fn a_track_again_refusal_defers_only_pairs_of_the_current_owner() {
        let pair = row("T", None).pair();
        let other = IdentityTokenIdentifier {
            identity_id: Identifier::from([2; 32]),
            ..pair
        };
        let mut state = IdentityTokensState {
            owner: Some((Network::Testnet, pair.identity_id)),
            ..Default::default()
        };
        let request = dispatched(state.dispatch_track_again(vec![pair, other]));
        state.record_error(&request, &TaskError::TokenBalanceRefreshInProgress, 0);
        assert_eq!(state.track_again_owed, Some(vec![pair]));
    }

    #[test]
    fn claimable_first_then_balance_with_unknown_before_zero() {
        let mut rows = vec![
            row("Zero", Some(0)),
            row("Small", Some(1)),
            row("Checking", None),
            row("Big", Some(1_000)),
            once_only(row("Claimable", Some(0)), None),
        ];
        sort_rows(&mut rows, TokenListSort::ClaimableFirst);
        assert_eq!(
            names(&rows),
            ["Claimable", "Big", "Small", "Checking", "Zero"]
        );
    }

    #[test]
    fn a_taken_once_claim_is_no_longer_claimable_and_sorts_by_balance() {
        let taken = once_only(row("Taken", Some(100)), Some(1));
        let mut rows = vec![taken, row("Bigger", Some(200))];
        sort_rows(&mut rows, TokenListSort::ClaimableFirst);
        assert_eq!(names(&rows), ["Bigger", "Taken"]);
    }

    /// Balances sort by what the user reads: 1 of an eight-decimal token is
    /// less than 1000 of a whole-unit token.
    #[test]
    fn balance_sort_compares_displayed_quantities_across_decimals() {
        let mut fine = row("Fine", Some(100_000_000));
        fine.token.token_config = with_decimals(8);
        let mut whole = row("Whole", Some(1_000));
        whole.token.token_config = with_decimals(0);
        let mut rows = vec![fine, whole];
        sort_rows(&mut rows, TokenListSort::BalanceHighToLow);
        assert_eq!(names(&rows), ["Whole", "Fine"]);
        sort_rows(&mut rows, TokenListSort::ClaimableFirst);
        assert_eq!(names(&rows), ["Whole", "Fine"]);
    }

    fn with_decimals(decimals: u8) -> TokenConfiguration {
        use dash_sdk::dpp::data_contract::associated_token::token_configuration::accessors::v0::TokenConfigurationV0Setters;
        use dash_sdk::dpp::data_contract::associated_token::token_configuration_convention::TokenConfigurationConvention;
        use dash_sdk::dpp::data_contract::associated_token::token_configuration_convention::v0::TokenConfigurationConventionV0;
        let mut config = TokenConfiguration::V0(TokenConfigurationV0::default_most_restrictive());
        config.set_conventions(TokenConfigurationConvention::V0(
            TokenConfigurationConventionV0 {
                localizations: Default::default(),
                decimals,
            },
        ));
        config
    }

    /// A failed check reaches the banner whatever its row shows.
    #[test]
    fn a_failed_check_reaches_the_banner_whatever_its_row_shows() {
        let cached = row("Cached", Some(5));
        let unknown = row("Unknown", None);
        let mut state = IdentityTokensState {
            rows: vec![cached.clone(), unknown.clone()].into(),
            ..owned_state()
        };
        let check = dispatched(state.dispatch_pair_check(cached.pair()));
        assert!(!state.should_suppress_error(&check, &TaskError::NoIdentitiesFound));
        state.record_error(&check, &TaskError::NoIdentitiesFound, 0);
        let check = dispatched(state.dispatch_pair_check(unknown.pair()));
        assert!(
            !state.should_suppress_error(&check, &TaskError::NoIdentitiesFound),
            "the row says it could not check, and the banner says so too"
        );
        state.record_error(&check, &TaskError::NoIdentitiesFound, 0);
    }

    #[test]
    fn sorting_borrowed_rows_works_the_same() {
        let rows = [row("b", Some(1)), row("A", None), row("c", Some(5))];
        let mut refs: Vec<&TokenRow> = rows.iter().collect();
        sort_rows(&mut refs, TokenListSort::BalanceHighToLow);
        assert_eq!(
            refs.iter().map(|row| row.name()).collect::<Vec<_>>(),
            ["c", "b", "A"]
        );
        sort_rows(&mut refs, TokenListSort::NameAToZ);
        assert_eq!(
            refs.iter().map(|row| row.name()).collect::<Vec<_>>(),
            ["A", "b", "c"]
        );
    }

    #[test]
    fn hide_zero_hides_a_fetched_zero_but_never_an_unknown_balance() {
        let prefs = IdentityTokensViewPrefs {
            hide_zero_balances: true,
            ..Default::default()
        };
        assert!(!row_is_listed(&row("Zero", Some(0)), &prefs, true));
        assert!(row_is_listed(&row("Checking", None), &prefs, true));
        assert!(row_is_listed(&row("Held", Some(3)), &prefs, true));
        assert!(row_is_listed(
            &row("Zero", Some(0)),
            &IdentityTokensViewPrefs::default(),
            true
        ));
    }

    #[test]
    fn filter_matches_name_or_id_case_insensitively() {
        let prefs = |filter: &str| IdentityTokensViewPrefs {
            filter: filter.into(),
            ..Default::default()
        };
        let coffee = row("DashCoffee", Some(1));
        assert!(row_is_listed(&coffee, &prefs("coffee"), true));
        assert!(row_is_listed(&coffee, &prefs("  "), true));
        assert!(row_is_listed(
            &coffee,
            &prefs(&coffee.token_id_base58()[..6].to_lowercase()),
            true
        ));
        assert!(!row_is_listed(&coffee, &prefs("points"), true));
    }

    #[test]
    fn the_filter_applies_only_while_its_box_is_shown() {
        let prefs = IdentityTokensViewPrefs {
            filter: "coffee".into(),
            ..Default::default()
        };
        let grit = row("Grit", Some(3));
        assert!(!filter_shown(MANY_TOKENS_THRESHOLD - 1));
        assert!(filter_shown(MANY_TOKENS_THRESHOLD));
        assert!(row_is_listed(&grit, &prefs, false));
        assert!(!row_is_listed(&grit, &prefs, true));
        assert!(row_is_listed(&row("DashCoffee", Some(1)), &prefs, true));
    }

    #[test]
    fn the_sort_applies_only_while_its_control_is_shown() {
        let prefs = IdentityTokensViewPrefs {
            sort: TokenListSort::NameAToZ,
            ..Default::default()
        };
        assert_eq!(listed_sort(&prefs, true), TokenListSort::NameAToZ);
        assert_eq!(listed_sort(&prefs, false), TokenListSort::default());
    }

    #[test]
    fn status_prefers_checking_then_key_then_claims() {
        assert_eq!(row_status(&row("T", None), false), RowStatus::Checking);
        let mut failed = row("T", None);
        failed.check_failed = true;
        assert_eq!(row_status(&failed, false), RowStatus::CouldNotCheck);

        assert_eq!(row_status(&row("T", Some(5)), false), RowStatus::None);
        assert_eq!(row_status(&row("T", Some(5)), true), RowStatus::AddKey);
        assert_eq!(
            row_status(&row("T", Some(0)), true),
            RowStatus::None,
            "nothing to send or claim, so no key is needed"
        );

        let once = once_only(row("AIR", Some(0)), None);
        assert_eq!(
            row_status(&once, false),
            RowStatus::CanClaimOnce(once.amount(100))
        );
        let once = once_only(row("AIR", Some(0)), Some(1_700_000_000_000));
        assert!(matches!(row_status(&once, false), RowStatus::ClaimedOn(_)));

        let rewards = with_recurring_rewards(row("DCF", Some(5)));
        assert_eq!(row_status(&rewards, false), RowStatus::RewardsMayBeWaiting);
    }

    #[test]
    fn tokens_review_unrepresentable_claim_time_keeps_the_claim_closed_without_a_date() {
        let taken = once_only(row("Taken", Some(0)), Some(u64::MAX));
        assert!(taken.open_once_claim().is_none());
        assert_eq!(row_status(&taken, false), RowStatus::None);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tokens_review_checking_one_pair_keeps_other_absent_balances_settled() {
        let dir = tempfile::tempdir().unwrap();
        let context = crate::context::test_support::wired_test_app_context(dir.path()).await;
        let mut state = owned_state();
        state.balances_refreshed_elsewhere(1, everyone());
        let target = row("A", None);
        let other = row("BB", None);
        let _ = state.dispatch_pair_check(target.pair());
        assert_eq!(
            state.row_status(&context, &target, false),
            RowStatus::Checking
        );
        assert_eq!(
            state.row_status(&context, &other, false),
            RowStatus::NoBalanceFound
        );

        // Once the backend admits the pair check, its shared refresh slot is
        // visible to the hub even when a different screen sent the request.
        let mut observing = owned_state();
        observing.balances_refreshed_elsewhere(1, everyone());
        context
            .active_token_balance_refresh
            .store(Some(std::sync::Arc::new(
                crate::backend_task::tokens::TokenBalanceRefreshScope::Pairs(
                    [target.pair()].into(),
                ),
            )));
        assert_eq!(
            observing.row_status(&context, &target, false),
            RowStatus::Checking
        );
        assert_eq!(
            observing.row_status(&context, &other, false),
            RowStatus::NoBalanceFound
        );
    }

    #[test]
    fn a_taken_once_claim_shows_its_local_date() {
        let mut taken = row("Taken", Some(1));
        taken.once_claim = Some(OnceClaim {
            amount: 100,
            claimed_at_ms: Some(1_700_000_000_000),
        });
        let expected = crate::model::datetime::instant_from_unix_millis(1_700_000_000_000)
            .map(crate::model::datetime::local_date)
            .expect("a representable instant");
        assert_eq!(taken.claimed_on_date(), Some(expected.clone()));
        assert_eq!(row_status(&taken, false), RowStatus::ClaimedOn(expected));
    }

    #[test]
    fn a_non_transferable_zero_row_needs_no_key() {
        let mut badge = row("FAN", Some(1));
        badge.token.token_config.set_transferable(false);
        assert!(!badge.transferable());
        assert_eq!(row_status(&badge, true), RowStatus::None);
    }

    #[test]
    fn home_card_needs_a_balance_or_a_claim() {
        assert!(!home_card_shows(&[], false));
        assert!(!home_card_shows(
            &[row("Zero", Some(0)), row("Checking", None)],
            false
        ));
        assert!(home_card_shows(
            &[row("Zero", Some(0)), row("Held", Some(1))],
            false
        ));
        assert!(home_card_shows(
            &[once_only(row("Air", Some(0)), None)],
            false
        ));
        assert!(
            !home_card_shows(&[once_only(row("Air", Some(0)), None)], true),
            "a view-only identity cannot take the claim"
        );
        assert!(!home_card_shows(
            &[with_recurring_rewards(row("Future", Some(0)))],
            false
        ));
    }

    #[test]
    fn detail_name_belongs_to_the_selected_identity_and_cached_token() {
        let token = row("Coffee", Some(1));
        let pair = token.pair();
        let mut state = IdentityTokensState {
            rows: vec![token].into(),
            ..Default::default()
        };
        assert_eq!(state.detail_name(pair.identity_id), None);
        state.detail = Some(pair);
        assert_eq!(state.detail_name(pair.identity_id), Some("Coffee"));
        assert_eq!(state.detail_name(Identifier::from([99; 32])), None);
        state.rows = Vec::new().into();
        assert_eq!(state.detail_name(pair.identity_id), None);
    }

    #[test]
    fn arrival_refresh_is_due_when_never_or_old() {
        let two_minutes = ARRIVAL_REFRESH_AFTER.as_millis() as u64;
        assert!(arrival_refresh_due(true, 0, None));
        assert!(arrival_refresh_due(true, two_minutes, Some(0)));
        assert!(!arrival_refresh_due(true, two_minutes - 1, Some(0)));
        assert!(!arrival_refresh_due(false, two_minutes, Some(0)));
    }

    /// The row still shows possible recurring rewards after the one-time claim.
    #[test]
    fn a_taken_once_claim_keeps_the_recurring_reward_hint() {
        let both = with_recurring_rewards(once_only(row("Both", Some(5)), Some(1_700_000_000_000)));
        assert!(both.open_once_claim().is_none());
        assert_eq!(row_status(&both, false), RowStatus::RewardsMayBeWaiting);
        assert!(home_card_shows(std::slice::from_ref(&both), false));
        let open = with_recurring_rewards(once_only(row("Both", Some(5)), None));
        assert_eq!(
            row_status(&open, false),
            RowStatus::CanClaimOnce(open.amount(100)),
            "an untaken once claim is named first"
        );
    }

    #[test]
    fn a_refresh_result_records_the_time() {
        let mut state = owned_state();
        let context = dispatched(state.dispatch_refresh());
        assert!(state.refresh_pending());
        assert!(!state.record_result(
            &BackendTaskContext::TokenBalanceRefresh,
            &BackendTaskSuccessResult::FetchedTokenBalances {
                read_identities: everyone()
            },
            7,
        ));
        assert!(state.refresh_pending(), "another dispatch settles nothing");
        assert!(state.record_result(
            &context,
            &BackendTaskSuccessResult::FetchedTokenBalances {
                read_identities: everyone()
            },
            7
        ));
        assert_eq!(state.last_refreshed_at_ms(), Some(7));
        assert!(!state.refresh_pending());
    }

    #[test]
    fn a_settled_task_is_no_longer_pending_whatever_it_returned() {
        let mut state = IdentityTokensState::default();
        let context = dispatched(state.dispatch_refresh());
        state.record_result(&context, &BackendTaskSuccessResult::SavedToken, 7);
        assert!(!state.refresh_pending());
        assert_eq!(state.last_refreshed_at_ms(), None);

        let context = dispatched(state.dispatch_refresh());
        state.record_error(&context, &TaskError::TokenBalanceRefreshInProgress, 0);
        assert!(!state.refresh_pending());
    }

    #[test]
    fn arrival_refused_between_the_due_check_and_dispatch_stays_owed() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = crate::context::test_support::test_app_context(dir.path());
        ctx.connection_status().set_spv_status(SpvStatus::Running);
        ctx.connection_status().set_masternodes_ready(true);
        let mut state = owned_state();
        state.arrive();
        assert_eq!(state.arrival(0, true, false), Arrival::Due);
        ctx.active_token_balance_refresh.store(Some(Arc::new(
            crate::backend_task::tokens::TokenBalanceRefreshScope::Pairs(
                [row("T", None).pair()].into(),
            ),
        )));
        assert!(matches!(state.dispatch_due_arrival(&ctx), AppAction::None));
        ctx.active_token_balance_refresh.store(None);
        assert!(matches!(
            state.load_action(&ctx, 1),
            AppAction::BackendTaskWithContext { .. }
        ));
    }

    #[test]
    fn an_incomplete_first_refresh_explains_the_retry_without_promising_cached_balances() {
        let error = TaskError::TokenBalancesNotChecked {
            identities: everyone(),
            read_identities: vec![],
        };
        assert_eq!(
            error.to_string(),
            "Some token balances could not be checked. Check your connection, then refresh the balances."
        );
    }

    #[test]
    fn an_arrival_stays_owed_until_the_network_is_synced_and_no_refresh_runs() {
        let mut state = IdentityTokensState {
            owner: Some((Network::Testnet, Identifier::from([1; 32]))),
            ..Default::default()
        };
        state.arrive();
        assert_eq!(state.arrival(0, false, false), Arrival::Owed);
        assert_eq!(state.arrival(0, true, true), Arrival::Owed);
        assert_eq!(state.arrival(0, true, false), Arrival::Due);
        state.balances_refreshed_elsewhere(0, everyone());
        assert_eq!(
            state.arrival(1, true, false),
            Arrival::NotDue,
            "another screen's fetch satisfies the arrival"
        );
    }

    /// The inline notice says what the error (and so the banner) says, so
    /// one failure shows one text.
    #[test]
    fn a_failed_refresh_shows_the_error_text_inline() {
        let mut state = IdentityTokensState::default();
        let error = TaskError::TokenBalanceRefreshDisconnected;
        let context = dispatched(state.dispatch_refresh());
        state.record_error(&context, &error, 0);
        assert_eq!(
            state.refresh_failure().map(RefreshFailure::message),
            Some(error.to_string().as_str())
        );
    }

    /// Upstream's own pass outlasting the wait is a failure the tab shows,
    /// not a refusal it retries quietly in a loop.
    #[test]
    fn a_long_upstream_pass_fails_the_refresh_instead_of_retrying() {
        let mut state = IdentityTokensState::default();
        let error = TaskError::TokenBalanceRefreshTookTooLong;
        let context = dispatched(state.dispatch_refresh());
        assert!(!state.should_suppress_error(&context, &error));
        state.record_error(&context, &error, 0);
        assert!(!state.retry_owed);
        assert!(state.refresh_failure().is_some());
    }

    /// A refresh that could not read the selected identity is a failure: no
    /// "Last updated", and unknown balances could not be checked.
    #[test]
    fn a_refresh_that_could_not_read_this_identity_fails() {
        let mut state = owned_state();
        let owner = state.owner.expect("owned").1;
        let context = dispatched(state.dispatch_refresh());
        let error = TaskError::TokenBalancesNotChecked {
            identities: vec![owner],
            read_identities: vec![],
        };
        state.record_error(&context, &error, 5);
        assert_eq!(state.last_refreshed_at_ms(), None);
        assert!(state.last_refresh_failed());
        assert!(state.refresh_failure().is_some());
    }

    /// Another identity's unread balances do not fail this identity's tab.
    #[test]
    fn partial_checks_remain_with_the_read_and_unread_identities_after_a_switch() {
        let mut state = owned_state();
        let unread = state.owner.unwrap().1;
        let read = Identifier::from([2; 32]);
        state.balances_refreshed_elsewhere(1, vec![unread, read]);
        let request = dispatched(state.dispatch_refresh());
        let error = TaskError::TokenBalancesNotChecked {
            identities: vec![unread],
            read_identities: vec![read],
        };
        state.record_error(&request, &error, 5);
        assert_eq!(state.last_refreshed_at_ms(), Some(1));
        assert!(state.refresh_failure().is_some());
        state.reset_for_identity_change();
        state.owner = Some((Network::Testnet, read));
        assert_eq!(state.last_refreshed_at_ms(), Some(5));
        assert!(state.refresh_failure().is_none());
        state.reset_for_identity_change();
        state.owner = Some((Network::Testnet, unread));
        assert_eq!(state.last_refreshed_at_ms(), Some(1));
        assert!(state.refresh_failure().is_some());
    }

    #[test]
    fn a_refresh_that_read_this_identity_counts_though_others_failed() {
        let mut state = owned_state();
        let owner = state.owner.expect("owned").1;
        let other = Identifier::from([0xEE; 32]);
        let context = dispatched(state.dispatch_refresh());
        let error = TaskError::TokenBalancesNotChecked {
            identities: vec![other],
            read_identities: vec![owner],
        };
        state.record_error(&context, &error, 5);
        assert_eq!(state.refreshed_at_ms_for(owner), Some(5));
        assert_eq!(state.refreshed_at_ms_for(other), None);
        assert!(state.refresh_failure().is_none());
    }

    #[test]
    fn an_in_progress_refresh_is_not_a_failure_but_a_timeout_is() {
        let mut state = IdentityTokensState::default();
        let context = dispatched(state.dispatch_refresh());
        assert!(state.should_suppress_error(&context, &TaskError::TokenBalanceRefreshInProgress));
        state.record_error(&context, &TaskError::TokenBalanceRefreshInProgress, 0);
        assert_eq!(state.refresh_failure(), None);

        let context = dispatched(state.dispatch_refresh());
        let timeout = tokio::runtime::Runtime::new()
            .expect("runtime")
            .block_on(async {
                tokio::time::timeout(Duration::ZERO, std::future::pending::<()>()).await
            })
            .expect_err("elapsed");
        state.record_error(
            &context,
            &TaskError::TokenBalanceRefreshTimeout { source: timeout },
            0,
        );
        assert!(state.refresh_failure().is_some());
        state.failure_dismissed = true;
        assert_eq!(state.refresh_failure(), None);
    }

    /// A failed full refresh leaves every unknown balance "could not check",
    /// and the first-load line never shows next to a failure.
    #[test]
    fn a_failed_full_refresh_marks_unknown_balances_and_ends_the_first_load() {
        let mut state = IdentityTokensState::default();
        let rows = [row("A", None), row("B", None)];
        assert!(state.first_load_shown(&rows, true));
        assert!(!state.first_load_shown(&rows, false), "nothing is running");
        assert!(
            !state.first_load_shown(&[row("A", Some(1)), row("B", None)], true),
            "a known balance ends the first load"
        );

        let context = dispatched(state.dispatch_refresh());
        state.record_error(&context, &TaskError::NoIdentitiesFound, 0);
        assert!(state.refresh_failure().is_some());
        assert!(state.last_refresh_failed());
        assert!(!state.first_load_shown(&rows, true));

        state.balances_refreshed_elsewhere(5, everyone());
        assert!(!state.last_refresh_failed());
        assert_eq!(state.refresh_failure(), None);
    }

    #[test]
    fn a_failed_pair_check_marks_the_row_until_it_succeeds() {
        let mut state = owned_state();
        let pair = row("T", None).pair();
        let context = dispatched(state.dispatch_pair_check(pair));
        assert!(!state.should_suppress_error(&context, &TaskError::NoIdentitiesFound));
        state.record_error(&context, &TaskError::NoIdentitiesFound, 0);
        assert_eq!(
            state.pair_check_results.get(&pair),
            Some(&PairCheckResult::Failed)
        );

        let context = dispatched(state.dispatch_pair_check(pair));
        assert!(state.record_result(
            &context,
            &BackendTaskSuccessResult::FetchedTokenBalances {
                read_identities: vec![]
            },
            1
        ));
        assert_eq!(
            state.pair_check_results.get(&pair),
            Some(&PairCheckResult::Succeeded)
        );
    }

    /// A retry of a failed row says it is checking until it settles, so
    /// "Try again" is not offered twice for one check.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_row_shows_checking_while_its_own_check_runs() {
        let dir = tempfile::tempdir().unwrap();
        let context = crate::context::test_support::wired_test_app_context(dir.path()).await;
        let mut state = IdentityTokensState::default();
        let mut token = row("T", None);
        token.check_failed = true;
        let mut other = row("Other", None);
        other.check_failed = true;

        let _ = state.dispatch_pair_check(token.pair());
        assert_eq!(
            state.row_status(&context, &token, false),
            RowStatus::Checking
        );
        assert_eq!(
            state.row_status(&context, &other, false),
            RowStatus::CouldNotCheck,
            "another row's failure stands"
        );

        let mut state = IdentityTokensState::default();
        let _ = state.dispatch_track_again(vec![token.pair()]);
        assert_eq!(
            state.row_status(&context, &token, false),
            RowStatus::Checking
        );
    }

    /// One pair's successful check outranks a failed full refresh for that
    /// row alone.
    #[test]
    fn a_successful_pair_check_clears_its_rows_full_refresh_failure() {
        let mut state = IdentityTokensState::default();
        let pair = row("T", None).pair();
        let refresh = dispatched(state.dispatch_refresh());
        state.record_error(&refresh, &TaskError::NoIdentitiesFound, 0);
        assert!(state.last_refresh_failed());
        let check = dispatched(state.dispatch_pair_check(pair));
        state.record_result(
            &check,
            &BackendTaskSuccessResult::FetchedTokenBalances {
                read_identities: vec![],
            },
            2,
        );
        assert!(!state.check_failed_for(pair));
        let other = IdentityTokenIdentifier {
            token_id: Identifier::from([7; 32]),
            ..pair
        };
        assert!(state.check_failed_for(other), "other rows stay failed");
    }

    /// An identity added after a full refresh read its roster was not
    /// covered: selecting it asks again, and its absent balances are not
    /// "No balance found." by that refresh's time.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_identity_added_after_the_refresh_roster_is_not_fresh() {
        let dir = tempfile::tempdir().unwrap();
        let context = crate::context::test_support::wired_test_app_context(dir.path()).await;
        let covered = Identifier::from([1; 32]);
        let added = Identifier::from([2; 32]);
        let mut state = IdentityTokensState {
            owner: Some((Network::Testnet, covered)),
            ..Default::default()
        };
        let refresh = dispatched(state.dispatch_refresh());
        state.record_result(
            &refresh,
            &BackendTaskSuccessResult::FetchedTokenBalances {
                read_identities: vec![covered],
            },
            1_000,
        );
        state.arrive();
        assert_eq!(state.arrival(1_001, true, false), Arrival::NotDue);

        state.reset_for_identity_change();
        state.owner = Some((Network::Testnet, added));
        assert_eq!(
            state.arrival(1_001, true, false),
            Arrival::Due,
            "the added identity's balances were never asked for"
        );
        let mut token = row("T", None);
        token.token.identity_id = added;
        assert_eq!(
            state.row_status(&context, &token, false),
            RowStatus::Checking
        );

        state.balances_refreshed_elsewhere(2_000, vec![covered, added]);
        assert_eq!(state.arrival(2_001, true, false), Arrival::NotDue);
    }

    /// A full refresh that fails after a pair's successful check is the
    /// latest word: the row can no longer say "No balance found.".
    #[test]
    fn a_later_full_refresh_failure_outranks_an_earlier_pair_success() {
        let mut state = IdentityTokensState::default();
        let pair = row("T", None).pair();
        let check = dispatched(state.dispatch_pair_check(pair));
        state.record_result(
            &check,
            &BackendTaskSuccessResult::FetchedTokenBalances {
                read_identities: vec![],
            },
            1,
        );
        assert!(!state.check_failed_for(pair));
        let refresh = dispatched(state.dispatch_refresh());
        state.record_error(&refresh, &TaskError::NoIdentitiesFound, 0);
        assert!(state.check_failed_for(pair));
    }

    /// A successful full refresh answers the failed checks of the identities
    /// it covered.
    #[test]
    fn a_full_refresh_clears_failed_checks_it_covered() {
        let mut state = IdentityTokensState::default();
        let pair = row("T", None).pair();
        let check = dispatched(state.dispatch_pair_check(pair));
        state.record_error(&check, &TaskError::NoIdentitiesFound, 0);
        assert!(state.check_failed_for(pair));
        state.balances_refreshed_elsewhere(5, vec![Identifier::from([3; 32])]);
        assert!(state.check_failed_for(pair), "another identity's refresh");
        state.balances_refreshed_elsewhere(6, everyone());
        assert!(!state.check_failed_for(pair));
    }

    /// Reading the dismissed tokens fails before anything is sent: the
    /// failure comes back to the caller instead of vanishing in the log.
    #[test]
    fn track_again_reports_an_unreadable_dismissal_list() {
        let dir = tempfile::tempdir().unwrap();
        // Unwired: the token store cannot be reached.
        let context = crate::context::test_support::test_app_context(dir.path());
        context
            .connection_status()
            .set_spv_status(SpvStatus::Running);
        context.connection_status().set_masternodes_ready(true);
        let identity = crate::context::test_support::bare_user_identity(
            Identifier::from([1; 32]),
            Network::Testnet,
        );
        let mut state = IdentityTokensState::default();
        assert!(state.track_again_action(&context, &identity).is_err());
        assert!(!state.track_again.is_pending());
    }

    /// An unreadable token store is reported, never shown as "no tokens".
    #[test]
    fn a_failed_row_read_is_kept_as_visible_state() {
        let dir = tempfile::tempdir().unwrap();
        // Unwired: the token store cannot be reached.
        let context = crate::context::test_support::test_app_context(dir.path());
        let identity = crate::context::test_support::bare_user_identity(
            Identifier::from([1; 32]),
            Network::Testnet,
        );
        let mut state = IdentityTokensState::default();
        assert!(state.rows(&context, &identity).is_empty());
        assert!(state.row_load_error().is_some());
        assert_eq!(state.arrival(0, true, false), Arrival::Due);
    }

    /// A token page or Stop tracking question about one identity's token
    /// never stays open for the next identity.
    #[test]
    fn an_identity_change_closes_the_token_page_and_dialog() {
        let mut state = IdentityTokensState {
            rows: vec![row("A", Some(1))].into(),
            ..Default::default()
        };
        let pair = state.rows[0].pair();
        state.stop_tracking_dialog = Some((ConfirmationDialog::new("Stop?", "Stop?"), pair));
        state.detail = Some(pair);
        state.reset_for_identity_change();
        assert!(state.stop_tracking_dialog.is_none());
        assert_eq!(state.detail, None);
        assert!(state.rows.is_empty());
    }

    #[test]
    fn stop_tracking_removes_the_row_at_once() {
        let mut state = IdentityTokensState {
            rows: vec![row("A", Some(1)), row("Bee", Some(2))].into(),
            ..Default::default()
        };
        let pair = state.rows[0].pair();
        state.detail = Some(pair);
        let _ = state.stop_tracking_action(pair);
        assert_eq!(names(&state.rows), ["Bee"]);
        assert_eq!(state.detail, None);
    }

    /// In-flight bookkeeping survives an identity switch, so an answer that
    /// arrives afterwards is still this tab's, never a global banner.
    #[test]
    fn a_refresh_error_after_an_identity_change_is_still_this_tabs() {
        let mut state = IdentityTokensState::default();
        let context = dispatched(state.dispatch_refresh());
        state.reset_for_identity_change();
        assert!(state.should_suppress_error(&context, &TaskError::TokenBalanceRefreshInProgress));
        state.record_error(&context, &TaskError::TokenBalanceRefreshInProgress, 0);
    }

    /// A balance refresh covers every identity it found stored, so switching
    /// to another of them keeps its time and does not ask the network again
    /// within the arrival window.
    #[test]
    fn an_identity_switch_keeps_the_refresh_time() {
        let mut state = IdentityTokensState::default();
        state.balances_refreshed_elsewhere(1_000, everyone());
        state.reset_for_identity_change();
        state.owner = Some((Network::Testnet, Identifier::from([2; 32])));
        assert_eq!(state.last_refreshed_at_ms(), Some(1_000));
        assert_eq!(state.arrival(2_000, true, false), Arrival::NotDue);
    }

    /// Two quick checks on different rows are both this tab's: neither error
    /// becomes a global banner and no check stays outstanding.
    #[test]
    fn a_second_pair_check_does_not_orphan_the_first() {
        let mut state = owned_state();
        let first_ctx = dispatched(state.dispatch_pair_check(row("First", None).pair()));
        let second_ctx = dispatched(state.dispatch_pair_check(row("Second", None).pair()));
        assert!(
            state.should_suppress_error(&first_ctx, &TaskError::TokenBalanceRefreshInProgress),
            "the first check is still ours, so its refusal stays quiet"
        );
        state.record_error(&first_ctx, &TaskError::TokenBalanceRefreshInProgress, 0);
        assert!(
            state.should_suppress_error(&second_ctx, &TaskError::TokenBalanceRefreshInProgress)
        );
        state.record_error(&second_ctx, &TaskError::TokenBalanceRefreshInProgress, 0);
        assert!(
            !state.pair_checks.is_pending(),
            "nothing of this tab is outstanding"
        );
    }

    /// A check refused because a refresh already runs is retried once that
    /// refresh ends, instead of leaving the row on "Checking balance…".
    #[test]
    fn an_in_flight_refusal_re_arms_a_refresh() {
        let mut state = IdentityTokensState::default();
        state.balances_refreshed_elsewhere(1_000, everyone());
        let context = dispatched(state.dispatch_pair_check(row("T", None).pair()));
        assert!(state.should_suppress_error(&context, &TaskError::TokenBalanceRefreshInProgress));
        state.record_error(&context, &TaskError::TokenBalanceRefreshInProgress, 0);
        assert_eq!(state.arrival(1_001, true, true), Arrival::Owed);
        assert_eq!(state.arrival(1_001, true, false), Arrival::Due);
    }

    /// "Track tokens again" refused while a refresh ran is sent again, with
    /// the same pairs, once the refresh ends.
    #[test]
    fn a_refused_track_again_is_sent_again_with_its_pairs() {
        let mut state = IdentityTokensState {
            owner: Some((Network::Testnet, row("A", None).pair().identity_id)),
            ..Default::default()
        };
        state.balances_refreshed_elsewhere(1_000, everyone());
        let pairs = vec![row("A", None).pair(), row("Bee", None).pair()];
        let context = dispatched(state.dispatch_track_again(pairs.clone()));
        assert!(state.should_suppress_error(&context, &TaskError::TokenBalanceRefreshInProgress));
        state.record_error(&context, &TaskError::TokenBalanceRefreshInProgress, 0);
        assert_eq!(state.track_again_owed, Some(pairs.clone()));
        assert_eq!(state.arrival(1_001, true, false), Arrival::Due);
        assert_eq!(state.arrival(1_001, true, true), Arrival::Owed);
    }

    /// A refresh refused because the network is still syncing is sent again
    /// once it can go out, even when the last refresh is still recent.
    #[test]
    fn a_refresh_refused_before_sync_is_sent_again_once_synced() {
        let mut state = IdentityTokensState::default();
        state.balances_refreshed_elsewhere(1_000, everyone());
        let context = dispatched(state.dispatch_refresh());
        assert!(state.should_suppress_error(&context, &TaskError::MasternodeListSyncPending));
        state.record_error(&context, &TaskError::MasternodeListSyncPending, 0);
        assert_eq!(state.refresh_failure(), None, "waiting is not a failure");
        assert_eq!(state.arrival(1_001, false, false), Arrival::Owed);
        assert_eq!(state.arrival(1_001, true, false), Arrival::Due);
    }

    /// "Track tokens again" refreshes only the selected identity's watch set,
    /// so it never counts as the full refresh another identity relies on.
    #[test]
    fn a_track_again_result_is_not_a_full_refresh() {
        let mut state = IdentityTokensState::default();
        let context = dispatched(state.dispatch_track_again(vec![row("A", None).pair()]));
        assert!(state.record_result(
            &context,
            &BackendTaskSuccessResult::FetchedTokenBalances {
                read_identities: vec![]
            },
            7
        ));
        assert!(!state.refresh_pending());
        assert_eq!(state.last_refreshed_at_ms(), None);

        state.reset_for_identity_change();
        assert_eq!(
            state.arrival(8, true, false),
            Arrival::Due,
            "the next identity still needs its own refresh"
        );
    }

    /// A failed "track again" marks only its own pairs "could not check": it
    /// is no full refresh, so another identity's unknown balances stay
    /// unmarked after a switch. A later success clears the pairs again.
    #[test]
    fn a_failed_track_again_marks_only_its_pairs() {
        let mut state = owned_state();
        let pairs = vec![row("A", None).pair(), row("Bee", None).pair()];
        let context = dispatched(state.dispatch_track_again(pairs.clone()));
        assert!(!state.should_suppress_error(&context, &TaskError::NoIdentitiesFound));
        state.record_error(&context, &TaskError::NoIdentitiesFound, 0);
        assert!(!state.last_refresh_failed());
        assert_eq!(state.refresh_failure(), None);
        assert!(
            pairs
                .iter()
                .all(|pair| state.pair_check_results.get(pair) == Some(&PairCheckResult::Failed))
        );

        let context = dispatched(state.dispatch_track_again(pairs.clone()));
        assert!(state.record_result(
            &context,
            &BackendTaskSuccessResult::FetchedTokenBalances {
                read_identities: vec![]
            },
            3
        ));
        assert!(
            state
                .pair_check_results
                .values()
                .all(|result| *result != PairCheckResult::Failed)
        );

        let context = dispatched(state.dispatch_track_again(pairs));
        state.record_error(&context, &TaskError::NoIdentitiesFound, 0);
        state.reset_for_identity_change();
        assert!(!state.last_refresh_failed());
        assert_eq!(state.refresh_failure(), None);
        assert!(
            state
                .pair_check_results
                .values()
                .all(|result| *result != PairCheckResult::Failed)
        );
    }

    /// A "track again" that failed reading or writing local storage may have
    /// left the dismissals in place, so its rows stay hidden and cannot show
    /// "could not check": the error goes to the banner instead. It still
    /// marks only its own pairs, never another identity's balances.
    #[test]
    fn a_track_again_storage_failure_reaches_the_banner() {
        let pairs = vec![row("A", None).pair(), row("Bee", None).pair()];
        for error in [
            TaskError::TokenStorage {
                source: crate::wallet_backend::KvAdapterError::Truncated,
            },
            TaskError::WalletBackendNotYetWired,
        ] {
            let mut state = IdentityTokensState::default();
            let context = dispatched(state.dispatch_track_again(pairs.clone()));
            assert!(
                !state.should_suppress_error(&context, &error),
                "{error:?} must reach the banner"
            );
            state.record_error(&context, &error, 0);
            assert!(!state.last_refresh_failed());
            assert_eq!(state.refresh_failure(), None);
            assert!(
                pairs.iter().all(
                    |pair| state.pair_check_results.get(pair) == Some(&PairCheckResult::Failed)
                )
            );
            state.reset_for_identity_change();
            assert!(
                state
                    .pair_check_results
                    .values()
                    .all(|result| *result != PairCheckResult::Failed)
            );
        }
    }

    /// Owed "track again" pairs belong to the identity that asked; switching
    /// identity drops them instead of retrying them for the wrong identity.
    #[test]
    fn an_identity_switch_drops_an_owed_track_again() {
        let mut state = IdentityTokensState {
            owner: Some((Network::Testnet, row("A", None).pair().identity_id)),
            ..Default::default()
        };
        state.balances_refreshed_elsewhere(1_000, everyone());
        let context = dispatched(state.dispatch_track_again(vec![row("A", None).pair()]));
        state.record_error(&context, &TaskError::TokenBalanceRefreshInProgress, 0);
        assert!(state.track_again_owed.is_some());

        state.reset_for_identity_change();
        state.owner = Some((Network::Testnet, Identifier::from([2; 32])));
        assert_eq!(state.track_again_owed, None);
        assert_eq!(
            state.arrival(1_001, true, false),
            Arrival::NotDue,
            "nothing is owed for the new identity"
        );
    }

    /// List controls not yet written when the identity changes are written
    /// to the device, never lost.
    #[test]
    fn switching_identity_saves_unsaved_list_controls() {
        let dir = tempfile::tempdir().unwrap();
        let context = crate::context::test_support::test_app_context(dir.path());
        context.set_det_kv_override_for_test(crate::wallet_backend::DetKv::from_store(Arc::new(
            crate::wallet_backend::kv_test_support::InMemoryKv::default(),
        )));
        let identity = |byte: u8| {
            crate::context::test_support::bare_user_identity(
                Identifier::from([byte; 32]),
                Network::Testnet,
            )
        };
        let mut state = IdentityTokensState::default();
        state.rows(&context, &identity(1));
        state.prefs(&context);
        state.edit_prefs(IdentityTokensViewPrefs {
            hide_zero_balances: true,
            ..Default::default()
        });
        assert!(!context.identity_tokens_view_prefs().hide_zero_balances);
        state.rows(&context, &identity(2));
        assert!(context.identity_tokens_view_prefs().hide_zero_balances);
        assert!(!state.prefs_dirty);
    }

    #[test]
    fn edited_prefs_are_dirty_until_saved() {
        let mut state = IdentityTokensState::default();
        assert!(!state.prefs_dirty);
        state.edit_prefs(IdentityTokensViewPrefs {
            hide_zero_balances: true,
            ..Default::default()
        });
        assert!(state.prefs_dirty);
        let same = state.prefs.clone().expect("edited");
        state.prefs_dirty = false;
        state.edit_prefs(same);
        assert!(!state.prefs_dirty, "an unchanged edit is not dirty");
    }

    /// A token cache notification re-reads the rows on the next frame, from
    /// this tab's task or another screen's; other domains leave them alone.
    #[test]
    fn a_token_cache_update_rereads_the_rows() {
        use crate::backend_task::CacheDomain;
        let mut state = IdentityTokensState::default();
        for (domain, rereads) in [
            (CacheDomain::Tokens, true),
            (CacheDomain::Identities, true),
            (CacheDomain::All, true),
            (CacheDomain::ContactPayments, false),
            (CacheDomain::Dpns, false),
        ] {
            state.rows_read_at = Some(Instant::now());
            state.cached_data_changed(domain);
            assert_eq!(state.rows_read_at.is_none(), rereads, "{domain:?}");
        }
    }
}
