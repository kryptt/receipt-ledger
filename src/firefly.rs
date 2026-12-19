//! Firefly III submission.
//!
//! Posts a single-split withdrawal transaction group to
//! `POST {base}/api/v1/transactions` with `error_if_duplicate_hash: true`.
//! Firefly answers a duplicate import with HTTP 422 — we parse the body and
//! treat *only* the duplicate-hash shape as success (the transaction is already
//! in the ledger), which makes re-runs idempotent. Any other 422 is a real
//! validation failure and routes to Review.
//!
//! Payload shape confirmed against the Firefly III v1 API docs: a transaction
//! group with a `transactions` array of splits; the group-level
//! `error_if_duplicate_hash` flag guards double-imports.

use std::collections::HashMap;
use std::sync::Mutex;

use anyhow::{Context, Result, anyhow};
use chrono::NaiveDate;
use reqwest::{Client, StatusCode};
use rust_decimal::{Decimal, RoundingStrategy};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::config::AccountId;
use crate::fx::FxClient;
use crate::schema::{Amount, Currency, Direction, Extracted, Money, Source};
use crate::statement::reconcile::ExistingJournal;
use crate::validate::{Validated, ValidatedTransfer};

/// Tag attached to every transaction this service books, for easy filtering in
/// Firefly.
const IMPORT_TAG: &str = "receipt-ledger";

/// Outcome of a submission attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubmitOutcome {
    /// Newly created in Firefly.
    Created,
    /// Firefly reported it as a duplicate (422) — already imported.
    Duplicate,
}

/// Outcome of a *checked* transfer submission ([`FireflyClient::submit_transfer_between`]).
///
/// The source leg books the exact figure that left the source account, so the
/// transfer currency must match the SOURCE account currency. A *destination*
/// currency difference is booked cross-currency (an FX-converted `foreign_amount`
/// leg); a *source* disagreement means the debit is unknown, so rather than guess
/// it the check surfaces a typed [`Self::CurrencyMismatch`] the caller routes to
/// Review — distinct from a network/submit `Err`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use = "a CurrencyMismatch must route the payment to Review, not be dropped"]
pub enum TransferSubmit {
    /// The transfer was submitted; carries the underlying create/duplicate result.
    Submitted(SubmitOutcome),
    /// The transfer currency did not match the SOURCE account currency — not
    /// submitted. The `reason` is ready to hand to the review mailbox.
    CurrencyMismatch { reason: String },
}

/// Outcome of an [`FireflyClient::correct_amount`] attempt (Phase-2 amount
/// auto-correction).
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use = "a Review outcome must route the statement to Review, not be dropped"]
pub enum CorrectionOutcome {
    /// The journal's amount was updated (PUT) to the statement's billed figure,
    /// with the old estimate recorded as a `bp-estimate:<old>` tag.
    Corrected,
    /// The journal already held the billed amount — nothing to do. Makes a re-run
    /// idempotent (after a prior correction, reconcile sees a match, not a
    /// mismatch — but this guards the racy case too).
    NoOp,
    /// Not corrected: a TOCTOU mismatch (the journal changed since reconcile read
    /// it) or the correction exceeded the bounded-delta guard. → Review.
    Review { reason: String },
}

/// The authoritative booking target for an account, as Firefly reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Target {
    /// ISO-4217 currency code the account books in.
    currency: String,
    /// The currency's real minor-unit precision (e.g. 2 for USD/EUR, 0 for
    /// JPY/KRW). Conversions round to exactly this many places.
    decimals: u32,
}

pub struct FireflyClient<'a> {
    http: &'a Client,
    base_url: String,
    token: String,
    /// FX-rate resolver, used to convert a charge into the target account's
    /// currency before booking. An FX failure propagates as `Err` so the
    /// message routes to Review rather than booking at the wrong amount.
    fx: &'a FxClient<'a>,
    /// PayPal Balance account id. The safe default for any PayPal record whose
    /// funding is not a credit product, so always present.
    paypal_balance_account: AccountId,
    /// PayPal Credit account id. `None` when unconfigured; a credit-funded
    /// PayPal record then errors out (→ Review).
    paypal_credit_account: Option<AccountId>,
    /// Banco Popular VISA USD account id. `None` when unconfigured; a non-DOP
    /// Banco Popular record then errors out (→ Review).
    banco_popular_usd_account: Option<AccountId>,
    /// Banco Popular VISA DOP account id. `None` when unconfigured; a DOP Banco
    /// Popular record then errors out (→ Review).
    banco_popular_dop_account: Option<AccountId>,
    /// Banco Popular USD savings account — the source of a USD-card statement
    /// payment booked as a transfer. `None` → such payments error out (→ Review).
    bp_paying_usd_account: Option<AccountId>,
    /// Banco Popular DOP checking account — the source of a DOP-card statement
    /// payment booked as a transfer. `None` → such payments error out (→ Review).
    bp_paying_dop_account: Option<AccountId>,
    /// Funding-account lookup for PayPal Credit *payment* receipts, keyed by the
    /// funding card's last-4. The payment transfer's source leg is resolved here;
    /// a last-4 absent from this map (or an empty map) routes the payment to
    /// Review rather than guessing a source. SWIFT wires use the dedicated
    /// [`swift_debtor_by_last4`](Self::swift_debtor_by_last4) map instead, so a
    /// colliding last-4 cannot mis-route across the two sources.
    paying_account_by_last4: HashMap<String, AccountId>,
    /// Source-account lookup for outbound SWIFT wires, keyed by the debtor IBAN's
    /// last-4. Dedicated to SWIFT (kept separate from
    /// [`paying_account_by_last4`](Self::paying_account_by_last4)); a last-4
    /// absent from this map (or an empty map) routes the wire to Review.
    swift_debtor_by_last4: HashMap<String, AccountId>,
    /// Destination-account lookup for outbound SWIFT wires, keyed by the
    /// creditor institution's normalized 8-char BIC. The wire transfer's
    /// destination leg (the user's own foreign account) is resolved here; a BIC
    /// absent from this map (or an empty map) routes the wire to Review rather
    /// than auto-booking a wire to an unmapped/third-party account.
    swift_dest_by_bic: HashMap<String, AccountId>,
    /// Receiving-account lookup for Banco Popular "transferencia recibida"
    /// deposits, keyed by the account last-4 the notification states. An absent
    /// last-4 (or empty map) routes the deposit to Review.
    bp_deposit_by_last4: HashMap<String, AccountId>,
    /// Per-account-id target cache: numeric account id → its Firefly
    /// `currency_code` + `decimal_places`. Authoritative source of the
    /// conversion target so we book in the account's real currency at its real
    /// precision. Populated lazily on first use.
    account_target: Mutex<HashMap<String, Target>>,
}

#[derive(Serialize)]
struct TransactionGroup<'a> {
    error_if_duplicate_hash: bool,
    apply_rules: bool,
    transactions: Vec<Split<'a>>,
}

impl<'a> TransactionGroup<'a> {
    /// A one-split group with the standard guards — the single place
    /// `error_if_duplicate_hash` (idempotency) and `apply_rules` are set, so the
    /// withdrawal and transfer builders can't drift on them.
    fn single(split: Split<'a>) -> Self {
        TransactionGroup {
            error_if_duplicate_hash: true,
            // Let Firefly rules fire (operator-authored, part of the trusted base).
            apply_rules: true,
            transactions: vec![split],
        }
    }
}

/// A split's destination: either a name (Firefly creates/looks-up an expense
/// account — for withdrawals) or an existing account id (for transfers). A sum
/// type so a split can never set both or neither; it serializes to exactly one
/// of `destination_name` / `destination_id` (flattened into the split).
enum Destination<'a> {
    Name(&'a str),
    Id(&'a str),
}

impl Serialize for Destination<'_> {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut m = s.serialize_map(Some(1))?;
        match self {
            Destination::Name(n) => m.serialize_entry("destination_name", n)?,
            Destination::Id(id) => m.serialize_entry("destination_id", id)?,
        }
        m.end()
    }
}

/// A split's source: an existing account id (withdrawals, transfers) or a
/// revenue-account name Firefly creates/looks up (deposits). Serializes to
/// exactly one of `source_id` / `source_name`, like [`Destination`].
enum Origin<'a> {
    Id(&'a str),
    Name(&'a str),
}

impl Serialize for Origin<'_> {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut m = s.serialize_map(Some(1))?;
        match self {
            Origin::Id(id) => m.serialize_entry("source_id", id)?,
            Origin::Name(n) => m.serialize_entry("source_name", n)?,
        }
        m.end()
    }
}

#[derive(Serialize)]
struct Split<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    date: String,
    amount: String,
    currency_code: &'a str,
    description: &'a str,
    external_id: &'a str,
    tags: Vec<&'a str>,
    /// Source — account id, or revenue name (deposit). Flattened to a single
    /// `source_id`/`source_name` key.
    #[serde(flatten)]
    source: Origin<'a>,
    /// Destination — name (withdrawal) or account id (transfer). Flattened to a
    /// single `destination_name`/`destination_id` key.
    #[serde(flatten)]
    destination: Destination<'a>,
    /// Original (pre-conversion) amount as a string, set only when the charge
    /// currency differs from the account currency. Firefly stores this as the
    /// transaction's "foreign amount" alongside the converted `amount`.
    #[serde(skip_serializing_if = "Option::is_none")]
    foreign_amount: Option<String>,
    /// ISO-4217 code of the original charge currency, paired with
    /// `foreign_amount`. Set only on a converted (cross-currency) split.
    #[serde(skip_serializing_if = "Option::is_none")]
    foreign_currency_code: Option<&'a str>,
    /// Firefly category name (Phase-2 MCC→category for statement charges). When
    /// `None` the key is omitted and the charge books uncategorized.
    #[serde(skip_serializing_if = "Option::is_none")]
    category_name: Option<&'a str>,
}

impl<'a> FireflyClient<'a> {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        http: &'a Client,
        base_url: impl Into<String>,
        token: impl Into<String>,
        fx: &'a FxClient<'a>,
        paypal_balance_account: AccountId,
        paypal_credit_account: Option<AccountId>,
        banco_popular_usd_account: Option<AccountId>,
        banco_popular_dop_account: Option<AccountId>,
        bp_paying_usd_account: Option<AccountId>,
        bp_paying_dop_account: Option<AccountId>,
        paying_account_by_last4: HashMap<String, AccountId>,
        swift_debtor_by_last4: HashMap<String, AccountId>,
        swift_dest_by_bic: HashMap<String, AccountId>,
    ) -> Self {
        Self {
            http,
            base_url: base_url.into(),
            token: token.into(),
            fx,
            paypal_balance_account,
            paypal_credit_account,
            banco_popular_usd_account,
            banco_popular_dop_account,
            bp_paying_usd_account,
            bp_paying_dop_account,
            paying_account_by_last4,
            swift_debtor_by_last4,
            swift_dest_by_bic,
            bp_deposit_by_last4: HashMap::new(),
            account_target: Mutex::new(HashMap::new()),
        }
    }

    /// Set the deposit-account map ([`deposit_account_for_last4`](Self::deposit_account_for_last4)).
    /// A setter rather than another `new` argument; unset means empty (every
    /// deposit → Review).
    #[must_use]
    pub fn with_bp_deposit_by_last4(mut self, map: HashMap<String, AccountId>) -> Self {
        self.bp_deposit_by_last4 = map;
        self
    }

    /// Resolve the receiving own account of a Banco Popular deposit from its
    /// last-4. `None` → the pipeline routes the deposit to Review.
    #[must_use]
    pub fn deposit_account_for_last4(&self, last4: &str) -> Option<&AccountId> {
        self.bp_deposit_by_last4.get(last4)
    }

    /// Submit a deposit: revenue account `revenue` (by name; Firefly creates it
    /// on first use) → own asset account `dest`. Reuses the transfer gate token
    /// ([`ValidatedTransfer`]: positive amount, known currency, non-empty
    /// description + dedup key), so the gate cannot be skipped. No FX: a
    /// currency that disagrees with `dest`'s own currency returns
    /// [`TransferSubmit::CurrencyMismatch`] (→ Review), never a guessed amount.
    pub async fn submit_deposit(
        &self,
        deposit: &ValidatedTransfer,
        revenue: &str,
        dest: &AccountId,
    ) -> Result<TransferSubmit> {
        let target = self.account_target(dest.as_str()).await?;
        let ccy = deposit.money().currency.as_str();
        if !ccy.eq_ignore_ascii_case(&target.currency) {
            return Ok(TransferSubmit::CurrencyMismatch {
                reason: format!(
                    "deposit currency {ccy} does not match destination account currency {}",
                    target.currency
                ),
            });
        }
        let group = build_deposit_group(deposit, revenue, dest.as_str());
        let outcome = self
            .post_group(&group, deposit.external_id(), "deposit")
            .await?;
        Ok(TransferSubmit::Submitted(outcome))
    }

    /// Submit one validated, deduped record as a withdrawal.
    ///
    /// Requires a [`Validated`] — an unvalidated [`Extracted`] cannot reach this
    /// call, so the validation gate is impossible to skip. `external_id` is the
    /// dedup key computed by [`crate::dedup`].
    ///
    /// Resolves the target account, its authoritative currency + precision, and
    /// the FX rate from the charge currency to that target — then builds and
    /// posts the split. Any of those resolutions failing is an `Err`, which the
    /// pipeline turns into a per-message Review (never a mis-booked amount).
    pub async fn submit(&self, record: &Validated, external_id: &str) -> Result<SubmitOutcome> {
        self.submit_with_category(record, external_id, None).await
    }

    /// Submit a withdrawal like [`submit`](Self::submit), additionally setting the
    /// Firefly `category_name` when `category` is `Some` (Phase-2 MCC→category for
    /// statement charges). `submit` is the `category = None` case.
    pub async fn submit_with_category(
        &self,
        record: &Validated,
        external_id: &str,
        category: Option<&str>,
    ) -> Result<SubmitOutcome> {
        let record = record.as_extracted();
        let account = self.route_account(record)?;
        let target = self.account_target(account.as_str()).await?;
        let rate = self
            .fx
            .rate(record.currency().as_str(), &target.currency, record.date)
            .await
            .context("resolving FX rate for conversion")?;

        let group = build_group(
            record,
            external_id,
            account.as_str(),
            &target,
            rate,
            category,
        );
        self.post_group(&group, external_id, "transaction").await
    }

    /// The Firefly search modifier that matches `external_id` **exactly**.
    ///
    /// NOT `external_id:` — that one is a substring match, so
    /// `external_id:"937380S"` happily matches `2U9499059X937380S`. Using it as a
    /// duplicate test would let a *prefix/suffix collision* suppress a real
    /// booking, which is strictly worse than the duplicate we are preventing.
    /// Verified against Firefly 6.6.3: `external_id_is:` returns 0 hits for both
    /// a truncated and a suffix query, `external_id:` returns the full match for
    /// both.
    const EXTERNAL_ID_EXACT: &'static str = "external_id_is";

    /// Find an already-booked transaction group with this exact `external_id`.
    ///
    /// Firefly core does NOT deduplicate on `external_id` — the maintainer's
    /// position is that "the API does not, and will not check for duplicates"
    /// (firefly-iii#2185). Its only guard is `error_if_duplicate_hash`, which
    /// compares a sha256 over the *entire submitted payload*
    /// (`TransactionJournalFactory::hashArray`), so two mails describing one
    /// transaction that extract to different amounts or funding accounts hash
    /// differently and both get booked. The official data-importer solves this
    /// client-side by searching `external_id` before submitting
    /// (`ApiSubmitter`, the "cell" detection method); this is the same approach.
    ///
    /// Results are re-checked field-by-field for exact equality rather than
    /// trusted from the query alone, so no quoting or matching quirk in the
    /// search backend can turn into a false positive that silently drops a
    /// charge.
    async fn find_by_external_id(&self, external_id: &str) -> Result<Option<String>> {
        // Built via `Url` rather than `RequestBuilder::query` — reqwest is
        // pulled in with default-features = false (see Cargo.toml) so the query
        // helper is not compiled in. `query_pairs_mut` percent-encodes, which
        // matters: the value is quoted and can contain characters that would
        // otherwise terminate the parameter.
        let mut url = reqwest::Url::parse(&format!(
            "{}/api/v1/search/transactions",
            self.base_url.trim_end_matches('/')
        ))
        .with_context(|| format!("building Firefly search URL from {}", self.base_url))?;
        url.query_pairs_mut()
            .append_pair(
                "query",
                &format!("{}:\"{external_id}\"", Self::EXTERNAL_ID_EXACT),
            )
            .append_pair("limit", "50");

        let resp = self
            .http
            .get(url)
            .bearer_auth(&self.token)
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .await
            .with_context(|| format!("searching Firefly for external_id {external_id}"))?;

        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            // Deliberately fatal: the caller turns this into a Review rather
            // than booking blind. A duplicate needs manual DB cleanup and, once
            // deleted, Firefly's `withTrashed()` hash check blocks re-import
            // forever — a Review is the recoverable failure, so prefer it.
            anyhow::bail!("Firefly search returned {status} for external_id {external_id}: {body}");
        }
        let found = resp
            .json::<SearchResponse>()
            .await
            .with_context(|| format!("decoding Firefly search for external_id {external_id}"))?;

        Ok(found
            .data
            .into_iter()
            .find(|group| {
                group
                    .attributes
                    .transactions
                    .iter()
                    .any(|split| split.external_id.as_deref() == Some(external_id))
            })
            .map(|group| group.id))
    }

    /// POST a transaction group and classify the response — the one place that
    /// decides Created vs Duplicate vs hard failure, shared by [`submit`] and
    /// [`submit_transfer`].
    ///
    /// Two guards, in order:
    /// 1. An exact `external_id` lookup ([`find_by_external_id`](Self::find_by_external_id)),
    ///    because Firefly will not do this for us.
    /// 2. `error_if_duplicate_hash` on the POST itself — still useful as a
    ///    backstop, but it only fires on byte-identical payloads and has a
    ///    sub-second check-then-insert race (every duplicate-hash collision
    ///    observed in this instance was created inside the same second).
    ///
    /// A 422 whose body is Firefly's duplicate-hash shape is success-as-duplicate
    /// (idempotent re-run); any other 422 (or non-2xx) is a real failure that
    /// bails (→ the pipeline routes the message to Review), never silently
    /// treated as Processed.
    async fn post_group(
        &self,
        group: &TransactionGroup<'_>,
        external_id: &str,
        kind: &str,
    ) -> Result<SubmitOutcome> {
        if let Some(existing) = self.find_by_external_id(external_id).await? {
            info!(
                %external_id,
                %kind,
                journal_group = %existing,
                "already booked (external_id match) — not double-booking"
            );
            return Ok(SubmitOutcome::Duplicate);
        }
        let url = format!(
            "{}/api/v1/transactions",
            self.base_url.trim_end_matches('/')
        );
        let resp = self
            .http
            .post(&url)
            .bearer_auth(&self.token)
            .header(reqwest::header::ACCEPT, "application/json")
            .json(group)
            .send()
            .await
            .with_context(|| format!("sending Firefly {kind} request"))?;

        let status = resp.status();
        if status.is_success() {
            info!(%external_id, %kind, "booked in Firefly");
            return Ok(SubmitOutcome::Created);
        }
        if status == StatusCode::UNPROCESSABLE_ENTITY {
            let body = resp.text().await.unwrap_or_default();
            if is_duplicate_error(&body) {
                info!(%external_id, %kind, "already imported (duplicate hash)");
                return Ok(SubmitOutcome::Duplicate);
            }
            warn!(%external_id, %kind, %body, "Firefly 422 was not a duplicate");
            anyhow::bail!("Firefly rejected {kind} (422): {body}");
        }
        let body = resp.text().await.unwrap_or_default();
        anyhow::bail!("Firefly returned {status} on {kind}: {body}")
    }

    /// Route to the Firefly account id for this record. Exhaustive over
    /// `Source` so a new variant forces a routing decision here rather than
    /// silently booking against the wrong account. Within each source the
    /// funding/currency rules pick balance-vs-credit (PayPal) or USD-vs-DOP
    /// (Banco Popular). A needed-but-unconfigured `Option` account is an `Err`,
    /// which the pipeline turns into a per-message Review. Pure: depends only on
    /// the record and the configured account ids.
    fn route_account(&self, record: &Extracted) -> Result<&AccountId> {
        let account = match record.source {
            Source::Paypal => {
                if is_paypal_credit_funding(record) {
                    self.paypal_credit_account
                        .as_ref()
                        .context("no Firefly account configured for PayPal Credit")?
                } else {
                    &self.paypal_balance_account
                }
            }
            Source::BancoPopular => {
                if record.currency().as_str() == "DOP" {
                    self.banco_popular_dop_account
                        .as_ref()
                        .context("no Firefly account configured for Banco Popular DOP")?
                } else {
                    self.banco_popular_usd_account
                        .as_ref()
                        .context("no Firefly account configured for Banco Popular USD")?
                }
            }
        };
        Ok(account)
    }

    /// The authoritative booking [`Target`] (currency + precision) of an
    /// account id, as Firefly reports it.
    ///
    /// Does `GET {base}/api/v1/accounts/{id}` and reads
    /// `data.attributes.currency_code` + `currency_decimal_places`, caching the
    /// result per id so a batch hits the network at most once per account.
    async fn account_target(&self, account: &str) -> Result<Target> {
        // Recover a poisoned cache rather than panicking the whole batch.
        if let Some(t) = self
            .account_target
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(account)
        {
            return Ok(t.clone());
        }

        let url = format!(
            "{}/api/v1/accounts/{}",
            self.base_url.trim_end_matches('/'),
            account
        );
        let resp = self
            .http
            .get(&url)
            .bearer_auth(&self.token)
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .await
            .with_context(|| format!("fetching Firefly account {account}"))?;

        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            anyhow::bail!("Firefly returned {status} fetching account {account}: {body}");
        }

        let target = parse_account_target(&body)
            .with_context(|| format!("reading currency for account {account}"))?;

        self.account_target
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(account.to_string(), target.clone());
        Ok(target)
    }

    /// Submit a statement payment as a Firefly `transfer` (paying bank account →
    /// card liability). Requires a [`ValidatedTransfer`], so the gate cannot be
    /// skipped. Routes both legs by the transfer currency (DOP → checking→107,
    /// else → savings→106); a needed-but-unconfigured account is an `Err`
    /// (→ Review). No FX: both legs are the same currency.
    pub async fn submit_transfer(&self, transfer: &ValidatedTransfer) -> Result<SubmitOutcome> {
        let (source, dest) = self.route_transfer_accounts(transfer)?;
        let group = build_transfer_group(transfer, source.as_str(), dest.as_str(), None);
        self.post_group(&group, transfer.external_id(), "transfer")
            .await
    }

    /// Submit a transfer between two **explicitly supplied** accounts: `source`
    /// (the funding account) → `dest` (the credit/card liability). Used by the
    /// PayPal-payment path, where the pipeline has already resolved both account
    /// ids from config (dest = PayPal Credit; source = the funding last-4 map) —
    /// so no currency-based routing is needed here. Shares the same
    /// `build_transfer_group` + `post_group` plumbing as [`submit_transfer`], so
    /// both transfer entry points stay in lockstep on idempotency + duplicate
    /// handling.
    ///
    /// This method reads both account [`Target`]s and decides the booking shape
    /// from the currencies:
    /// - the transfer currency MUST equal the **source** account currency (the
    ///   source leg books the exact figure that left it); a disagreement returns
    ///   [`TransferSubmit::CurrencyMismatch`] (→ the caller routes to Review),
    ///   since we cannot know the source-currency debit;
    /// - if the **destination** currency equals the transfer currency, both legs
    ///   book at the same figure with no FX leg;
    /// - if the destination currency differs (e.g. a USD wire into a EUR own
    ///   account), the destination leg carries an FX-estimated `foreign_amount`
    ///   in the destination currency (the exact received amount after the
    ///   beneficiary bank's conversion is unknown — the same modeling choice as a
    ///   foreign card charge in [`build_group`]). The FX call failing is an `Err`
    ///   (→ Review), never a transfer booked at an unknown rate.
    ///
    /// `build_transfer_group`/`post_group` is reached only after the source-leg
    /// agreement holds, so no caller can submit a transfer whose debit currency
    /// is unknown.
    pub async fn submit_transfer_between(
        &self,
        transfer: &ValidatedTransfer,
        source: &AccountId,
        dest: &AccountId,
    ) -> Result<TransferSubmit> {
        let source_target = self.account_target(source.as_str()).await?;
        let dest_target = self.account_target(dest.as_str()).await?;
        let tc = transfer.money().currency.as_str();
        if let Some(reason) = transfer_source_currency_mismatch(tc, &source_target.currency) {
            return Ok(TransferSubmit::CurrencyMismatch { reason });
        }

        let group = if tc.eq_ignore_ascii_case(&dest_target.currency) {
            // Same currency on both legs — no FX leg.
            build_transfer_group(transfer, source.as_str(), dest.as_str(), None)
        } else {
            // Cross-currency: convert the settled amount into the destination
            // account's currency for the `foreign_amount` leg.
            let rate = self
                .fx
                .rate(tc, &dest_target.currency, transfer.date())
                .await
                .with_context(|| {
                    format!(
                        "resolving FX rate {tc}->{} for cross-currency transfer",
                        dest_target.currency
                    )
                })?;
            let converted =
                convert_amount(transfer.money().amount.value(), rate, dest_target.decimals);
            build_transfer_group(
                transfer,
                source.as_str(),
                dest.as_str(),
                Some((converted, &dest_target.currency)),
            )
        };
        let outcome = self
            .post_group(&group, transfer.external_id(), "transfer")
            .await?;
        Ok(TransferSubmit::Submitted(outcome))
    }

    /// Phase-2 amount auto-correction: rewrite the matched journal `group_id`'s
    /// account-currency amount to the statement's `billed` figure (the bank's
    /// actual VISA-billed amount, vs our ECB `expected` estimate), recording the
    /// old estimate as a `bp-estimate:<old>` tag for audit.
    ///
    /// Reads the journal fresh (TOCTOU), then [`correction_decision`] gates the
    /// write: a journal that changed since reconcile read it, or a correction
    /// beyond `max_pct`, returns [`CorrectionOutcome::Review`] without touching
    /// it; one already at `billed` is a [`CorrectionOutcome::NoOp`]. Only a clean
    /// `Corrected` decision issues the PUT. The foreign leg (original charge
    /// currency/amount) is resent verbatim so it is preserved. A multi-split group
    /// is refused (→ Review) — our bookings are single-split, so a multi-split
    /// match is unexpected and must not be blindly rewritten.
    pub async fn correct_amount(
        &self,
        group_id: &str,
        expected: Decimal,
        billed: Decimal,
        max_pct: Decimal,
    ) -> Result<CorrectionOutcome> {
        let url = format!(
            "{}/api/v1/transactions/{}",
            self.base_url.trim_end_matches('/'),
            group_id
        );
        // 1. Fresh read (TOCTOU).
        let resp = self
            .http
            .get(&url)
            .bearer_auth(&self.token)
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .await
            .with_context(|| format!("reading Firefly journal {group_id}"))?;
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            anyhow::bail!("Firefly returned {status} reading journal {group_id}: {body}");
        }
        let env: TxSingleEnvelope = serde_json::from_str(&body)
            .with_context(|| format!("decoding Firefly journal {group_id}"))?;
        let mut splits = env.data.attributes.transactions;
        if splits.len() != 1 {
            return Ok(CorrectionOutcome::Review {
                reason: format!(
                    "journal {group_id} has {} splits (expected 1); not auto-correcting",
                    splits.len()
                ),
            });
        }
        let split = splits.remove(0);
        // Fail closed: without the inner journal id a PUT can't target this split
        // (Firefly would treat an id-less split as a new one and drop the
        // original). Never overwrite blind — route to Review.
        if split.transaction_journal_id.trim().is_empty() {
            return Ok(CorrectionOutcome::Review {
                reason: format!(
                    "journal {group_id} split has no transaction_journal_id; not auto-correcting"
                ),
            });
        }
        let current = split_magnitude(&split.amount).ok_or_else(|| {
            anyhow!(
                "journal {group_id} has an unparseable amount {:?}",
                split.amount
            )
        })?;

        // 2. Gate.
        match correction_decision(current, expected, billed, max_pct) {
            CorrectionOutcome::Corrected => {}
            other => return Ok(other),
        }

        // 3. PUT the corrected amount + audit tag (existing tags preserved; the
        //    foreign leg resent verbatim).
        let audit = format!("bp-estimate:{}", expected.normalize());
        let mut tags = split.tags;
        if !tags.iter().any(|t| t == &audit) {
            tags.push(audit);
        }
        let payload = CorrectionPut {
            transactions: vec![CorrectionSplit {
                transaction_journal_id: split.transaction_journal_id,
                amount: billed.normalize().to_string(),
                tags,
                foreign_amount: split.foreign_amount,
                foreign_currency_code: split.foreign_currency_code,
            }],
        };
        let resp = self
            .http
            .put(&url)
            .bearer_auth(&self.token)
            .header(reqwest::header::ACCEPT, "application/json")
            .json(&payload)
            .send()
            .await
            .with_context(|| format!("correcting Firefly journal {group_id}"))?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            anyhow::bail!("Firefly returned {status} correcting journal {group_id}: {body}");
        }
        info!(journal = group_id, from = %expected.normalize(), to = %billed.normalize(), "auto-corrected amount to statement billed figure");
        Ok(CorrectionOutcome::Corrected)
    }

    /// Phase-2 symmetric double-book probe (consumo path): does a statement
    /// booking (`bpstmt:`) already cover this `record`'s charge? Routes the
    /// record's account, lists the in-window `receipt-ledger` journals, and runs
    /// the pure [`statement_already_booked`](crate::statement::reconcile::statement_already_booked)
    /// matcher. `Some(journal)` → the caller routes to Review instead of booking a
    /// duplicate; `None` → safe to book. A read failure propagates as `Err`.
    pub async fn statement_duplicate_probe(
        &self,
        record: &Extracted,
        p: &crate::statement::reconcile::ReconcileParams,
        aliases: &[(String, String)],
    ) -> Result<Option<ExistingJournal>> {
        let account = self.route_account(record)?;
        let window = chrono::Duration::days(p.date_window_days);
        let journals = self
            .list_transactions(account, record.date - window, record.date + window)
            .await?;
        Ok(crate::statement::reconcile::statement_already_booked(
            &record.merchant,
            record.date,
            &journals,
            p,
            aliases,
        )
        .cloned())
    }

    /// The configured PayPal Credit account, when present — the destination leg
    /// of a PayPal-payment transfer. `None` routes the payment to Review.
    #[must_use]
    pub fn paypal_credit_account(&self) -> Option<&AccountId> {
        self.paypal_credit_account.as_ref()
    }

    /// Resolve the funding (source) account for a PayPal-payment transfer from
    /// the receipt's `funding_last4` against the configured map. `None` when the
    /// last-4 is absent (or the map is empty) — the pipeline then routes the
    /// payment to Review rather than guessing a source account.
    #[must_use]
    pub fn paying_account_for_last4(&self, last4: &str) -> Option<&AccountId> {
        self.paying_account_by_last4.get(last4)
    }

    /// Resolve the source (debtor) account for an outbound SWIFT wire from the
    /// debtor IBAN's last-4 against the DEDICATED SWIFT debtor map. `None` when
    /// the last-4 is absent (or the map is empty) — the pipeline then routes the
    /// wire to Review rather than guessing a source account. Kept separate from
    /// [`paying_account_for_last4`](Self::paying_account_for_last4) so a PayPal
    /// funding last-4 and a BPD IBAN last-4 cannot collide.
    #[must_use]
    pub fn swift_debtor_for_last4(&self, last4: &str) -> Option<&AccountId> {
        self.swift_debtor_by_last4.get(last4)
    }

    /// Resolve the destination (foreign own-account) for an outbound SWIFT wire
    /// from the creditor institution's normalized 8-char BIC against the
    /// configured map. The lookup uppercases the BIC so it matches the
    /// uppercased map keys regardless of case. `None` when the BIC is absent (or
    /// the map is empty) — the pipeline then routes the wire to Review rather
    /// than auto-booking a wire to an unmapped/third-party account.
    #[must_use]
    pub fn swift_dest_for_bic(&self, bic: &str) -> Option<&AccountId> {
        self.swift_dest_by_bic.get(&bic.to_ascii_uppercase())
    }

    /// Resolve `(source paying account, destination card account)` for a transfer
    /// by its currency. DOP → checking + DOP card (107); anything else → USD
    /// savings + USD card (106). A needed-but-unconfigured account is an `Err`.
    fn route_transfer_accounts(
        &self,
        transfer: &ValidatedTransfer,
    ) -> Result<(&AccountId, &AccountId)> {
        let dop = transfer.money().currency.as_str() == "DOP";
        let (source, dest) = if dop {
            (
                self.bp_paying_dop_account.as_ref(),
                self.banco_popular_dop_account.as_ref(),
            )
        } else {
            (
                self.bp_paying_usd_account.as_ref(),
                self.banco_popular_usd_account.as_ref(),
            )
        };
        let kind = if dop { "DOP" } else { "USD" };
        let source =
            source.with_context(|| format!("no Banco Popular {kind} paying account configured"))?;
        let dest =
            dest.with_context(|| format!("no Banco Popular {kind} card account configured"))?;
        Ok((source, dest))
    }

    /// List this service's previously-booked **withdrawals** on `account` in the
    /// `[start, end]` window, as [`ExistingJournal`]s — the input the statement
    /// reconciler matches its charges against.
    ///
    /// Calls `GET {base}/api/v1/accounts/{id}/transactions?type=withdrawal&start&end`
    /// and walks `meta.pagination` to the last page. Only `receipt-ledger`-tagged
    /// splits are returned, so manually-entered transactions are not mistaken for
    /// our bookings.
    pub async fn list_transactions(
        &self,
        account: &AccountId,
        start: NaiveDate,
        end: NaiveDate,
    ) -> Result<Vec<ExistingJournal>> {
        // A safety cap on the page walk: we trust the server's `total_pages`, but
        // a buggy/misbehaving endpoint reporting a huge value must not spin this
        // CronJob forever. A statement cycle is dozens of rows; 1000 pages is
        // astronomically more than real.
        const MAX_PAGES: u32 = 1000;

        let mut out = Vec::new();
        let mut skipped_total = 0usize;
        let mut page = 1u32;
        loop {
            let url = format!(
                "{}/api/v1/accounts/{}/transactions?type=withdrawal&start={start}&end={end}&page={page}",
                self.base_url.trim_end_matches('/'),
                account.as_str(),
            );
            let resp = self
                .http
                .get(&url)
                .bearer_auth(&self.token)
                .header(reqwest::header::ACCEPT, "application/json")
                .send()
                .await
                .with_context(|| {
                    format!("listing transactions for account {}", account.as_str())
                })?;

            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            if !status.is_success() {
                anyhow::bail!(
                    "Firefly returned {status} listing account {}: {body}",
                    account.as_str()
                );
            }

            let (mut journals, pagination, skipped) =
                parse_transactions_page(&body).with_context(|| {
                    format!("parsing transactions page {page} for {}", account.as_str())
                })?;
            out.append(&mut journals);
            skipped_total += skipped;

            if pagination.total_pages == 0 || page >= pagination.total_pages {
                break;
            }
            if page >= MAX_PAGES {
                warn!(
                    account = account.as_str(),
                    total_pages = pagination.total_pages,
                    "pagination cap hit; stopping"
                );
                break;
            }
            page += 1;
        }
        if skipped_total > 0 {
            // Loud, not silent: a non-zero skip means tagged splits failed to
            // parse — the wiring should treat this cycle's reconcile as suspect.
            warn!(
                account = account.as_str(),
                skipped = skipped_total,
                "skipped unparseable receipt-ledger transactions while listing"
            );
        }
        Ok(out)
    }

    /// Read the merchant-alias map from a Firefly rule-group identified by
    /// `group_title`: each rule's `description_*` trigger value paired with its
    /// `set_destination_account` action value (the canonical payee). The
    /// reconciler applies these to both sides before fuzzy matching. Returns an
    /// empty map (not an error) when the group doesn't exist.
    pub async fn fetch_alias_map(&self, group_title: &str) -> Result<Vec<(String, String)>> {
        let base = self.base_url.trim_end_matches('/');
        // 1. resolve the group id by title.
        let groups_body = self
            .get_json(&format!("{base}/api/v1/rule-groups?limit=200"))
            .await
            .context("listing Firefly rule-groups")?;
        let Some(group_id) = find_rule_group_id(&groups_body, group_title) else {
            warn!(
                group = group_title,
                "alias rule-group not found; no merchant aliases applied"
            );
            return Ok(Vec::new());
        };
        // 2. read its rules and extract (trigger → canonical) pairs.
        let rules_body = self
            .get_json(&format!(
                "{base}/api/v1/rule-groups/{group_id}/rules?limit=500"
            ))
            .await
            .with_context(|| format!("listing rules in group {group_id}"))?;
        let map = parse_alias_rules(&rules_body)?;
        info!(
            group = group_title,
            aliases = map.len(),
            "loaded merchant alias map"
        );
        Ok(map)
    }

    /// GET a URL with auth + Accept, returning the body on 2xx (else an error).
    async fn get_json(&self, url: &str) -> Result<String> {
        let resp = self
            .http
            .get(url)
            .bearer_auth(&self.token)
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .await
            .context("sending Firefly GET")?;
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            anyhow::bail!("Firefly returned {status} for {url}: {body}");
        }
        Ok(body)
    }
}

/// Firefly's transaction-list envelope: `{"data":[...], "meta":{"pagination":{...}}}`.
#[derive(Deserialize)]
struct TxListEnvelope {
    #[serde(default)]
    data: Vec<TxGroup>,
    #[serde(default)]
    meta: TxMeta,
}

/// A transaction *group* (the `{id}` a later `PUT /transactions/{id}` targets),
/// holding one or more splits under `attributes.transactions`.
#[derive(Deserialize)]
struct TxGroup {
    id: String,
    attributes: TxAttributes,
}

#[derive(Deserialize)]
struct TxAttributes {
    #[serde(default)]
    transactions: Vec<TxSplit>,
}

#[derive(Deserialize)]
struct TxSplit {
    /// The inner journal id (distinct from the group id) — the handle a
    /// `PUT /transactions/{group}` uses to target this split for an update.
    #[serde(default)]
    transaction_journal_id: String,
    #[serde(default)]
    date: String,
    #[serde(default)]
    amount: String,
    #[serde(default)]
    currency_code: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    external_id: Option<String>,
    #[serde(default)]
    tags: Vec<String>,
    /// Foreign-leg fields, preserved verbatim across an amount correction (only
    /// the account-currency `amount` changes; the original charge currency/amount
    /// do not).
    #[serde(default)]
    foreign_amount: Option<String>,
    #[serde(default)]
    foreign_currency_code: Option<String>,
}

#[derive(Deserialize, Default)]
struct TxMeta {
    #[serde(default)]
    pagination: Pagination,
}

/// Firefly pagination block. `total_pages` 0 (absent) → single page.
#[derive(Deserialize, Default, Debug, Clone, Copy, PartialEq, Eq)]
struct Pagination {
    #[serde(default)]
    total_pages: u32,
}

// --- rule-group / rules (merchant alias map) -------------------------------

/// `GET /api/v1/search/transactions` — only the fields the external_id dedup
/// check needs. Everything else in the payload is ignored by serde.
#[derive(Deserialize)]
struct SearchResponse {
    #[serde(default)]
    data: Vec<SearchGroup>,
}
#[derive(Deserialize)]
struct SearchGroup {
    id: String,
    attributes: SearchGroupAttrs,
}
#[derive(Deserialize)]
struct SearchGroupAttrs {
    #[serde(default)]
    transactions: Vec<SearchSplit>,
}
#[derive(Deserialize)]
struct SearchSplit {
    /// `null` on splits that carry no external id — never equal to a real key.
    #[serde(default)]
    external_id: Option<String>,
}

#[derive(Deserialize)]
struct RuleGroupList {
    #[serde(default)]
    data: Vec<RuleGroupItem>,
}
#[derive(Deserialize)]
struct RuleGroupItem {
    id: String,
    attributes: RuleGroupAttrs,
}
#[derive(Deserialize)]
struct RuleGroupAttrs {
    #[serde(default)]
    title: String,
}
#[derive(Deserialize)]
struct RuleList {
    #[serde(default)]
    data: Vec<RuleItem>,
}
#[derive(Deserialize)]
struct RuleItem {
    attributes: RuleAttrs,
}
#[derive(Deserialize)]
struct RuleAttrs {
    #[serde(default)]
    triggers: Vec<RuleClause>,
    #[serde(default)]
    actions: Vec<RuleClause>,
}
#[derive(Deserialize)]
struct RuleClause {
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    value: String,
}

/// Find a rule-group's id by (case-insensitive) title. Pure.
fn find_rule_group_id(body: &str, title: &str) -> Option<String> {
    let list: RuleGroupList = serde_json::from_str(body).ok()?;
    list.data
        .into_iter()
        .find(|g| g.attributes.title.eq_ignore_ascii_case(title))
        .map(|g| g.id)
}

/// Extract `(lowercased description trigger → canonical payee)` pairs from a
/// rules-list body: each rule's first `description_*` trigger and its
/// `set_destination_account` action. Pure — unit-testable.
fn parse_alias_rules(body: &str) -> Result<Vec<(String, String)>> {
    let list: RuleList = serde_json::from_str(body).context("decoding Firefly rules JSON")?;
    let mut map = Vec::new();
    for rule in list.data {
        let trigger = rule
            .attributes
            .triggers
            .iter()
            .find(|t| t.kind.starts_with("description_"))
            .map(|t| t.value.trim().to_lowercase());
        let canonical = rule
            .attributes
            .actions
            .iter()
            .find(|a| a.kind == "set_destination_account")
            .map(|a| a.value.trim().to_string());
        if let (Some(t), Some(c)) = (trigger, canonical)
            && !t.is_empty()
            && !c.is_empty()
        {
            map.push((t, c));
        }
    }
    Ok(map)
}

/// Parse one page of the transaction-list response into [`ExistingJournal`]s
/// (one per `receipt-ledger`-tagged split), the pagination block, and a count of
/// tagged splits that were **skipped** because their date/amount/currency would
/// not parse. Pure — no I/O — so the JSON contract is unit-testable.
///
/// The skip count is surfaced (not swallowed) so the caller can react if a
/// Firefly serialization change ever silently drops every split — which would
/// otherwise make the reconciler treat every charge as missing and mass-book
/// duplicates. See [`crate::statement`] notes / `feedback_no_silent_catchall`.
fn parse_transactions_page(body: &str) -> Result<(Vec<ExistingJournal>, Pagination, usize)> {
    let env: TxListEnvelope =
        serde_json::from_str(body).context("decoding Firefly transaction list JSON")?;
    let mut journals = Vec::new();
    let mut skipped = 0usize;
    for group in env.data {
        for split in group.attributes.transactions {
            if !split.tags.iter().any(|t| t == IMPORT_TAG) {
                continue; // not ours — not a skip
            }
            match existing_journal(&group.id, &split) {
                Some(j) => journals.push(j),
                None => skipped += 1,
            }
        }
    }
    Ok((journals, env.meta.pagination, skipped))
}

/// Build an [`ExistingJournal`] from a tagged split, or `None` if any field is
/// unusable (unparseable date/amount/currency, or an amount whose scale exceeds
/// [`Amount::MAX_SCALE`] — not a real currency figure). The booked amount is
/// taken as a positive magnitude (`abs`, trailing zeros trimmed) so it compares
/// cleanly against a statement charge's non-negative [`Amount`], regardless of
/// the sign convention Firefly returns. `None` here is counted as a skip by the
/// caller (never silently dropped).
/// Parse a Firefly split's `amount` string to a positive magnitude (abs, trailing
/// zeros trimmed). Firefly's sign convention varies by transaction type, so the
/// magnitude is what both reconciliation and amount-correction compare on. `None`
/// when the string is not a decimal. Shared by [`existing_journal`] and
/// [`FireflyClient::correct_amount`] so the normalization rule lives once.
fn split_magnitude(amount: &str) -> Option<Decimal> {
    Decimal::from_str_exact(amount.trim())
        .ok()
        .map(|d| d.abs().normalize())
}

fn existing_journal(group_id: &str, split: &TxSplit) -> Option<ExistingJournal> {
    let date = parse_firefly_date(&split.date)?;
    let magnitude = split_magnitude(&split.amount)?;
    let amount = Amount::parse(&magnitude.to_string()).ok()?;
    let currency = Currency::parse(split.currency_code.trim()).ok()?;
    Some(ExistingJournal {
        id: group_id.to_string(),
        date,
        amount: Money::new(amount, currency),
        merchant: split.description.trim().to_string(),
        external_id: split.external_id.clone().filter(|s| !s.trim().is_empty()),
    })
}

/// Firefly dates are RFC3339 (`2026-04-21T00:00:00-04:00`); fall back to the
/// leading `YYYY-MM-DD`. Returns the calendar date.
fn parse_firefly_date(s: &str) -> Option<NaiveDate> {
    let t = s.trim();
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(t) {
        return Some(dt.date_naive());
    }
    t.get(..10)
        .and_then(|d| NaiveDate::parse_from_str(d, "%Y-%m-%d").ok())
}

/// The Firefly single-account envelope: `{"data":{"attributes":{...}}}`.
#[derive(Deserialize)]
struct AccountEnvelope {
    data: AccountData,
}
#[derive(Deserialize)]
struct AccountData {
    attributes: AccountAttributes,
}
#[derive(Deserialize)]
struct AccountAttributes {
    currency_code: Option<String>,
    /// Firefly reports the currency's minor-unit precision here. Absent on some
    /// account kinds; we default to 2 (the overwhelming common case) only when
    /// the currency_code is present but this field is not.
    currency_decimal_places: Option<u32>,
}

/// Extract the booking [`Target`] (currency + precision) from a Firefly account
/// response. Pure — no I/O — so it is unit-testable. Errors when the currency
/// is absent or blank so the caller never converts against an unknown target.
fn parse_account_target(body: &str) -> Result<Target> {
    let env: AccountEnvelope =
        serde_json::from_str(body).context("decoding Firefly account JSON")?;
    let currency = match env.data.attributes.currency_code {
        Some(code) if !code.trim().is_empty() => code.trim().to_string(),
        _ => return Err(anyhow!("account response missing currency_code")),
    };
    let decimals = env.data.attributes.currency_decimal_places.unwrap_or(2);
    Ok(Target { currency, decimals })
}

/// Convert `amount` at `rate` into a target currency, rounded to that currency's
/// real minor-unit precision (`decimals`: 2 for USD/EUR, 0 for JPY/KRW) with
/// banker's rounding (`MidpointNearestEven`) — over a large batch it does not
/// bias the ledger high or low. The single place the conversion + rounding policy
/// lives, shared by foreign-charge withdrawals ([`build_group`]) and
/// cross-currency transfers (see [`submit_transfer_between`]). Pure.
fn convert_amount(amount: Decimal, rate: Decimal, decimals: u32) -> Decimal {
    (amount * rate).round_dp_with_strategy(decimals, RoundingStrategy::MidpointNearestEven)
}

/// Build the transaction group for a record, given the resolved `account` id,
/// its `target` (currency + precision), and the conversion `rate` (multiply the
/// record amount by it to get the target-currency amount). Pure — no I/O — so
/// the conversion and foreign-amount shaping are unit-testable without a live
/// Firefly or FX API.
///
/// When the record currency already equals the target currency the split books
/// unchanged: `amount` is the record amount, no foreign fields. Otherwise the
/// split books the converted `amount` (rounded to the TARGET currency's real
/// `decimals`) in the target currency and carries the original as Firefly's
/// `foreign_amount` + `foreign_currency_code`.
fn build_group<'b>(
    record: &'b Extracted,
    external_id: &'b str,
    account: &'b str,
    target: &'b Target,
    rate: Decimal,
    category: Option<&'b str>,
) -> TransactionGroup<'b> {
    let kind = match record.direction {
        Direction::Out => "withdrawal",
        Direction::In => "deposit",
    };

    let amount = record.amount().value();
    let same_currency = record
        .currency()
        .as_str()
        .eq_ignore_ascii_case(&target.currency);
    let (amount, foreign_amount, foreign_currency_code) = if same_currency {
        // No conversion: book the record amount in the target currency.
        (amount.normalize().to_string(), None, None)
    } else {
        // Convert to the account currency; the original rides as the foreign leg.
        let converted = convert_amount(amount, rate, target.decimals);
        (
            converted.normalize().to_string(),
            Some(amount.normalize().to_string()),
            Some(record.currency().as_str()),
        )
    };

    TransactionGroup::single(Split {
        kind,
        date: record.date.to_string(),
        amount,
        currency_code: &target.currency,
        description: &record.merchant,
        external_id,
        tags: vec![IMPORT_TAG],
        source: Origin::Id(account),
        // The merchant becomes the expense (destination) account.
        destination: Destination::Name(&record.merchant),
        foreign_amount,
        foreign_currency_code,
        category_name: category,
    })
}

/// Whether a transfer's currency disagrees with the **source** account currency.
///
/// The source leg books the exact figure that left the source account, so the
/// transfer currency MUST equal the source account currency — otherwise we don't
/// know how much left in the source's own currency and must route to Review
/// (never guess the debit). A *destination*-currency difference, by contrast, is
/// representable and supported: the destination leg carries an FX-estimated
/// `foreign_amount` (see [`build_transfer_group`]'s `foreign` argument), exactly
/// as a foreign card charge does in [`build_group`]. Returns `Some(reason)` on a
/// source disagreement, else `None`. Case-insensitive. Pure.
fn transfer_source_currency_mismatch(
    transfer_currency: &str,
    source_currency: &str,
) -> Option<String> {
    if !transfer_currency.eq_ignore_ascii_case(source_currency) {
        return Some(format!(
            "transfer currency {transfer_currency} does not match source account currency {source_currency}"
        ));
    }
    None
}

/// Build a `transfer` group: `source` → `dest`. `amount`/`currency_code` is
/// ALWAYS the source leg — the exact figure that left `source` in the transfer
/// currency. `foreign` distinguishes the two transfer shapes:
/// - `None` — same currency on both legs (a statement card payment, or a
///   same-currency wire): no FX leg.
/// - `Some((converted, dest_currency))` — a cross-currency transfer (e.g. a USD
///   wire into a EUR own account): `converted` (the destination-currency
///   estimate from [`convert_amount`]) rides as Firefly's `foreign_amount`. The
///   estimate is necessary because the exact figure credited after the
///   beneficiary bank's own conversion is not in the wire confirmation — the
///   same modeling choice [`build_group`] makes for a foreign card charge.
///
/// Pure — unit-testable without a live Firefly or FX API.
fn build_transfer_group<'b>(
    transfer: &'b ValidatedTransfer,
    source: &'b str,
    dest: &'b str,
    foreign: Option<(Decimal, &'b str)>,
) -> TransactionGroup<'b> {
    let (foreign_amount, foreign_currency_code) = match foreign {
        Some((converted, ccy)) => (Some(converted.normalize().to_string()), Some(ccy)),
        None => (None, None),
    };
    TransactionGroup::single(Split {
        kind: "transfer",
        date: transfer.date().to_string(),
        amount: transfer.money().amount.value().normalize().to_string(),
        currency_code: transfer.money().currency.as_str(),
        description: transfer.description(),
        external_id: transfer.external_id(),
        tags: vec![IMPORT_TAG],
        source: Origin::Id(source),
        destination: Destination::Id(dest),
        foreign_amount,
        foreign_currency_code,
        // Transfers (statement payments / wires) are not categorized.
        category_name: None,
    })
}

/// Build a `deposit` group: revenue account (by name) → own asset `dest`.
fn build_deposit_group<'b>(
    deposit: &'b ValidatedTransfer,
    revenue: &'b str,
    dest: &'b str,
) -> TransactionGroup<'b> {
    TransactionGroup::single(Split {
        kind: "deposit",
        date: deposit.date().to_string(),
        amount: deposit.money().amount.value().normalize().to_string(),
        currency_code: deposit.money().currency.as_str(),
        description: deposit.description(),
        external_id: deposit.external_id(),
        tags: vec![IMPORT_TAG],
        source: Origin::Name(revenue),
        destination: Destination::Id(dest),
        foreign_amount: None,
        foreign_currency_code: None,
        category_name: None,
    })
}

/// Decide whether a matched charge's booked amount should be auto-corrected to
/// the statement's billed figure. Pure — the I/O (read-then-PUT) lives in
/// [`FireflyClient::correct_amount`], so the guards are unit-testable.
///
/// - `current`  — the journal's freshly-read amount (account currency).
/// - `expected` — the estimate reconcile matched against (`AmountMismatch.booked`).
/// - `billed`   — the statement's authoritative amount (`AmountMismatch.statement`).
/// - `max_pct`  — max `|billed − expected| / expected` (percent) before Review.
///
/// (`rust_decimal` equality is by value, so trailing-zero differences don't
/// matter.)
pub(crate) fn correction_decision(
    current: Decimal,
    expected: Decimal,
    billed: Decimal,
    max_pct: Decimal,
) -> CorrectionOutcome {
    if current == billed {
        // Already at the billed figure (a prior correction, or a race) → no-op.
        return CorrectionOutcome::NoOp;
    }
    if current != expected {
        // TOCTOU: a human or another process changed the journal between
        // reconcile's read and now. Never overwrite that value.
        return CorrectionOutcome::Review {
            reason: format!(
                "journal amount {} changed since reconcile (expected estimate {}); not auto-correcting",
                current.normalize(),
                expected.normalize()
            ),
        };
    }
    if expected.is_zero() {
        return CorrectionOutcome::Review {
            reason: "booked estimate is zero; cannot bound the correction".to_string(),
        };
    }
    let delta_pct = ((billed - expected) / expected).abs() * Decimal::from(100);
    if delta_pct > max_pct {
        return CorrectionOutcome::Review {
            reason: format!(
                "correction {} → {} is {}% (exceeds max {}%)",
                expected.normalize(),
                billed.normalize(),
                delta_pct.round_dp(1).normalize(),
                max_pct.normalize()
            ),
        };
    }
    CorrectionOutcome::Corrected
}

/// Single-transaction GET envelope: `GET /transactions/{id}` returns one group
/// under `data` (vs the list endpoint's `data: [...]`).
#[derive(Deserialize)]
struct TxSingleEnvelope {
    data: TxGroup,
}

/// `PUT /transactions/{id}` body for an amount correction: a partial split update
/// keyed by `transaction_journal_id`. Only the fields we resend are touched;
/// `tags` replaces the set (so we resend the existing tags plus the audit tag),
/// and the foreign leg is resent verbatim so it is never dropped.
#[derive(Serialize)]
struct CorrectionPut {
    transactions: Vec<CorrectionSplit>,
}

#[derive(Serialize)]
struct CorrectionSplit {
    transaction_journal_id: String,
    amount: String,
    tags: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    foreign_amount: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    foreign_currency_code: Option<String>,
}

/// Funding hints that mark a PayPal record as funded by a credit product (→ the
/// PayPal Credit liability account) rather than the PayPal balance. Matched
/// case-insensitively as substrings of the trimmed `account_hint`. "credit" is
/// deliberately broad: in a PayPal funding hint it can only mean the credit
/// product. An empty/absent hint is not a credit signal — it defaults to the
/// balance account.
const PAYPAL_CREDIT_HINTS: &[&str] = &[
    "paypal credit",
    "pay later",
    "pay in 4",
    "pay in4",
    "pay monthly",
    "credit",
];

/// Public, pure view of the PayPal funding classification, for the eval harness
/// (and anything that needs to predict routing without the live client). `true`
/// → PayPal Credit liability account; `false` → PayPal Balance asset account.
/// Identical logic to the private [`is_paypal_credit_funding`] the submit path
/// uses, so the eval scores the *real* routing decision.
#[must_use]
pub fn paypal_is_credit_funded(record: &Extracted) -> bool {
    is_paypal_credit_funding(record)
}

/// Classify a PayPal record's funding method from its `account_hint`.
///
/// Returns `true` when the hint names a PayPal credit product, so the record
/// books against the PayPal Credit liability account; `false` (the default)
/// routes it to the PayPal Balance account. Pure — depends only on the record.
fn is_paypal_credit_funding(record: &Extracted) -> bool {
    match record.account_hint.as_deref() {
        Some(hint) => {
            let hint = hint.trim().to_ascii_lowercase();
            PAYPAL_CREDIT_HINTS
                .iter()
                .any(|needle| hint.contains(needle))
        }
        None => false,
    }
}

/// The Firefly 422 validation-error envelope. Firefly returns
/// `{"message": "...", "errors": {"field": ["msg", ...], ...}}`. A duplicate
/// import surfaces as an error message about a duplicate transaction hash.
#[derive(Deserialize)]
struct ValidationError {
    #[serde(default)]
    message: String,
    #[serde(default)]
    errors: HashMap<String, Vec<String>>,
}

/// Whether a 422 body is Firefly's duplicate-hash rejection specifically.
///
/// We parse the JSON and look for the duplicate phrasing in either the
/// top-level `message` or any field error (Firefly phrases it as "Duplicate of
/// transaction #N." and attaches it under a `transactions.N.description`-style
/// key). Any other 422 shape is NOT a duplicate — it is a real validation
/// failure the caller must surface. A body that does not parse as the expected
/// envelope is conservatively treated as not-a-duplicate.
fn is_duplicate_error(body: &str) -> bool {
    let Ok(parsed) = serde_json::from_str::<ValidationError>(body) else {
        return false;
    };
    // Firefly's exact phrasing is "Duplicate of transaction #N." Match that
    // contiguous phrase rather than the looser "duplicate" + "transaction"
    // anywhere, so an unrelated rule message mentioning both words is not
    // misread as a duplicate (which would silently drop a real charge).
    let mentions_duplicate = |s: &str| s.to_ascii_lowercase().contains("duplicate of transaction");
    if mentions_duplicate(&parsed.message) {
        return true;
    }
    parsed
        .errors
        .values()
        .flatten()
        .any(|msg| mentions_duplicate(msg))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fx::FxClient;
    use crate::schema::{Amount, Currency, Direction, Money, Source};
    use chrono::NaiveDate;
    use rust_decimal::Decimal;
    use std::str::FromStr;

    fn acct(id: &str) -> AccountId {
        AccountId::parse(id).unwrap()
    }

    fn usd_target() -> Target {
        Target {
            currency: "USD".to_string(),
            decimals: 2,
        }
    }

    /// A PayPal record with a configurable funding hint and currency. Defaults
    /// to a balance-funded EUR purchase.
    fn paypal_record(account_hint: Option<&str>, currency: &str) -> Extracted {
        Extracted {
            source: Source::Paypal,
            external_id: Some("8XY12345AB678901C".to_string()),
            money: Money::new(
                Amount::parse("149.99").unwrap(),
                Currency::parse(currency).unwrap(),
            ),
            direction: Direction::Out,
            date: NaiveDate::from_ymd_opt(2026, 5, 11).unwrap(),
            merchant: "Example Merchant B.V.".to_string(),
            account_hint: account_hint.map(str::to_string),
            status: "approved".to_string(),
            raw_ref: "TESTORDER0123456".to_string(),
        }
    }

    /// A Banco Popular record with a configurable currency.
    fn banco_record(currency: &str) -> Extracted {
        Extracted {
            source: Source::BancoPopular,
            external_id: None,
            money: Money::new(
                Amount::parse("1.50").unwrap(),
                Currency::parse(currency).unwrap(),
            ),
            direction: Direction::Out,
            date: NaiveDate::from_ymd_opt(2026, 5, 27).unwrap(),
            merchant: "Example Cafe Amsterdam".to_string(),
            account_hint: Some("1234".to_string()),
            status: "Aprobada".to_string(),
            raw_ref: String::new(),
        }
    }

    /// A throwaway FX client; the build/routing tests below never call its
    /// `rate` (they exercise the pure `route_account`/`build_group` directly),
    /// so the URL is never contacted.
    fn fx(http: &Client) -> FxClient<'_> {
        FxClient::new(http, "http://fx.invalid")
    }

    /// A client wired with the production account ids.
    fn client<'a>(http: &'a Client, fx: &'a FxClient<'a>) -> FireflyClient<'a> {
        FireflyClient::new(
            http,
            "http://firefly:8080",
            "tok",
            fx,
            acct("103"),       // PayPal Balance
            Some(acct("105")), // PayPal Credit
            Some(acct("106")), // Banco Popular USD
            Some(acct("107")), // Banco Popular DOP
            Some(acct("201")), // BP USD savings (paying)
            Some(acct("202")), // BP DOP checking (paying)
            HashMap::from([
                ("0130".to_string(), acct("1")), // PayPal-payment funding by last-4
            ]),
            HashMap::from([
                ("4189".to_string(), acct("127")), // SWIFT debtor IBAN last-4 (BPD)
            ]),
            HashMap::from([
                ("CHASUS33".to_string(), acct("1")), // SWIFT creditor BIC → own foreign account
                ("ABNANL2A".to_string(), acct("8")),
            ]),
        )
    }

    /// A one-shot loopback HTTP stub. Serves `bodies` in order, one per
    /// connection, and returns every request it saw (request line + body) so a
    /// test can assert what was NOT sent. No new dependencies — same approach as
    /// the telemetry export test.
    fn stub_server(bodies: Vec<(u16, String)>) -> (String, std::thread::JoinHandle<Vec<String>>) {
        use std::io::{Read as _, Write as _};

        let listener =
            std::net::TcpListener::bind("127.0.0.1:0").expect("bind a loopback firefly stub");
        let port = listener
            .local_addr()
            .expect("the bound listener has a local address")
            .port();
        let handle = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for (status, body) in bodies {
                let Ok((mut sock, _)) = listener.accept() else {
                    break;
                };
                let mut buf = [0u8; 8192];
                let n = sock.read(&mut buf).unwrap_or(0);
                seen.push(String::from_utf8_lossy(&buf[..n]).to_string());
                let reason = if status == 200 { "OK" } else { "Error" };
                let resp = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes());
                let _ = sock.flush();
            }
            seen
        });
        (format!("http://127.0.0.1:{port}"), handle)
    }

    /// A `GET /search/transactions` payload whose single split carries `ext`.
    fn search_hit(ext: &str) -> String {
        format!(
            r#"{{"data":[{{"id":"1771","attributes":{{"transactions":[{{"external_id":"{ext}"}}]}}}}]}}"#
        )
    }

    /// Minimal well-formed split. `post_group` never inspects its contents —
    /// these tests are about the dedup decision, not the payload shape (that is
    /// covered by the `builds_*` tests).
    fn stub_split<'a>(external_id: &'a str) -> Split<'a> {
        Split {
            kind: "withdrawal",
            date: "2026-06-29".to_string(),
            amount: "10.00".to_string(),
            currency_code: "USD",
            description: "stub",
            external_id,
            tags: vec![],
            source: Origin::Id("103"),
            destination: Destination::Name("Merchant"),
            foreign_amount: None,
            foreign_currency_code: None,
            category_name: None,
        }
    }

    fn stub_client<'a>(http: &'a Client, fx: &'a FxClient<'a>, base: &str) -> FireflyClient<'a> {
        FireflyClient::new(
            http,
            base,
            "tok",
            fx,
            acct("103"),
            Some(acct("105")),
            Some(acct("106")),
            Some(acct("107")),
            Some(acct("201")),
            Some(acct("202")),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
        )
    }

    /// The whole point: an existing transaction with this exact external_id
    /// means Duplicate, and NO POST is attempted. Firefly will not do this for
    /// us (firefly-iii#2185), so if this regresses we silently double-book.
    #[tokio::test]
    async fn exact_external_id_hit_is_a_duplicate_and_posts_nothing() {
        let (base, handle) = stub_server(vec![(200, search_hit("2U9499059X937380S"))]);
        let http = Client::new();
        let fxc = fx(&http);
        let c = stub_client(&http, &fxc, &base);

        let group = TransactionGroup::single(stub_split("2U9499059X937380S"));
        let outcome = c
            .post_group(&group, "2U9499059X937380S", "transaction")
            .await
            .expect("a duplicate is a normal outcome, not an error");

        assert!(matches!(outcome, SubmitOutcome::Duplicate));
        let seen = handle.join().expect("stub thread joins");
        assert_eq!(seen.len(), 1, "only the search should have been sent");
        assert!(
            seen[0].starts_with("GET /api/v1/search/transactions"),
            "expected only a search, got: {}",
            seen[0].lines().next().unwrap_or_default()
        );
    }

    fn deposit(currency: &str) -> crate::validate::ValidatedTransfer {
        match crate::validate::validate_transfer(
            Money::new(
                Amount::parse("240000.22").unwrap(),
                Currency::parse(currency).unwrap(),
            ),
            NaiveDate::from_ymd_opt(2026, 11, 28).unwrap(),
            "Transferencia recibida (APP POPULAR)".to_string(),
            format!("bpd-recibida:4476:2026-11-28:240000.22:APP-POPULAR:{currency}"),
        ) {
            crate::validate::TransferVerdict::Booked(t) => t,
            crate::validate::TransferVerdict::Review { reason } => panic!("{reason}"),
        }
    }

    fn account_json(currency: &str) -> String {
        format!(
            r#"{{"data":{{"attributes":{{"currency_code":"{currency}","currency_decimal_places":2}}}}}}"#
        )
    }

    /// A deposit posts `type: deposit` from the revenue account BY NAME into
    /// the own account BY ID — the shape the 2026 prod rows were hand-fixed to.
    #[tokio::test]
    async fn deposit_posts_revenue_name_into_own_account() {
        let (base, handle) = stub_server(vec![
            (200, account_json("DOP")),
            (200, r#"{"data":[]}"#.to_string()),
            (200, "{}".to_string()),
        ]);
        let http = Client::new();
        let fx = FxClient::new(&http, "http://fx.invalid");
        let c = stub_client(&http, &fx, &base);
        let out = c
            .submit_deposit(&deposit("DOP"), "Transferencia recibida", &acct("128"))
            .await
            .unwrap();
        assert!(matches!(
            out,
            TransferSubmit::Submitted(SubmitOutcome::Created)
        ));
        let seen = handle.join().unwrap();
        let post = seen.last().unwrap();
        assert!(post.starts_with("POST /api/v1/transactions"), "{post}");
        let body: serde_json::Value =
            serde_json::from_str(post.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        let split = &body["transactions"][0];
        assert_eq!(split["type"], "deposit");
        assert_eq!(split["source_name"], "Transferencia recibida");
        assert!(split.get("source_id").is_none());
        assert_eq!(split["destination_id"], "128");
        assert_eq!(split["amount"], "240000.22");
        assert_eq!(split["currency_code"], "DOP");
    }

    /// A notification currency that disagrees with the mapped account (e.g. a
    /// DOP amount into the EUR 'Popular Europeo') is a Review; nothing posted.
    #[tokio::test]
    async fn deposit_currency_mismatch_posts_nothing() {
        let (base, handle) = stub_server(vec![(200, account_json("EUR"))]);
        let http = Client::new();
        let fx = FxClient::new(&http, "http://fx.invalid");
        let c = stub_client(&http, &fx, &base);
        let out = c
            .submit_deposit(&deposit("DOP"), "Transferencia recibida", &acct("782"))
            .await
            .unwrap();
        assert!(matches!(out, TransferSubmit::CurrencyMismatch { .. }));
        assert_eq!(handle.join().unwrap().len(), 1, "only the account GET");
    }

    /// Firefly's `external_id:` modifier is a SUBSTRING match, so a search can
    /// return a transaction whose id merely contains ours. Treating that as a
    /// duplicate would silently drop a real charge — worse than the duplicate
    /// being prevented. We re-check equality on the response, so a near-miss
    /// must fall through to the POST.
    #[tokio::test]
    async fn substring_external_id_is_not_treated_as_a_duplicate() {
        let (base, handle) = stub_server(vec![
            // The stored id merely CONTAINS the one we are about to book.
            (200, search_hit("PREFIX-2U9499059X937380S-SUFFIX")),
            (200, r#"{"data":{"id":"9"}}"#.to_string()),
        ]);
        let http = Client::new();
        let fxc = fx(&http);
        let c = stub_client(&http, &fxc, &base);

        let group = TransactionGroup::single(stub_split("2U9499059X937380S"));
        let outcome = c
            .post_group(&group, "2U9499059X937380S", "transaction")
            .await
            .expect("a non-matching search must not fail the booking");

        assert!(matches!(outcome, SubmitOutcome::Created));
        let seen = handle.join().expect("stub thread joins");
        assert_eq!(seen.len(), 2, "search then POST");
        assert!(seen[1].starts_with("POST /api/v1/transactions"));
    }

    /// A search that errors is fatal, NOT "assume it's new and book it". The
    /// caller turns this into a Review; a wrong duplicate needs manual DB
    /// cleanup and, once deleted, Firefly's `withTrashed()` hash check blocks
    /// re-import permanently. Review is the recoverable failure.
    #[tokio::test]
    async fn search_failure_does_not_fall_through_to_booking() {
        let (base, handle) = stub_server(vec![(500, r#"{"message":"boom"}"#.to_string())]);
        let http = Client::new();
        let fxc = fx(&http);
        let c = stub_client(&http, &fxc, &base);

        let group = TransactionGroup::single(stub_split("2U9499059X937380S"));
        let err = c
            .post_group(&group, "any-id", "transaction")
            .await
            .expect_err("a failed duplicate check must not book blind");

        assert!(
            format!("{err:#}").contains("search returned 500"),
            "error should name the failed search, got: {err:#}"
        );
        let seen = handle.join().expect("stub thread joins");
        assert_eq!(seen.len(), 1, "must not POST after a failed search");
    }

    #[test]
    fn builds_withdrawal_same_currency_without_foreign_fields() {
        // A same-currency target books unchanged: no foreign fields.
        let rec = paypal_record(Some("Balance"), "EUR");
        let target = Target {
            currency: "EUR".to_string(),
            decimals: 2,
        };
        let group = build_group(
            &rec,
            "8XY12345AB678901C",
            "103",
            &target,
            Decimal::ONE,
            None,
        );
        let json = serde_json::to_value(&group).unwrap();

        assert_eq!(json["error_if_duplicate_hash"], true);
        let split = &json["transactions"][0];
        assert_eq!(split["type"], "withdrawal");
        assert_eq!(split["amount"], "149.99");
        assert_eq!(split["currency_code"], "EUR");
        assert_eq!(split["external_id"], "8XY12345AB678901C");
        assert_eq!(split["source_id"], "103");
        assert_eq!(split["destination_name"], "Example Merchant B.V.");
        assert_eq!(split["tags"][0], "receipt-ledger");
        assert_eq!(split["date"], "2026-05-11");
        assert!(split.get("foreign_amount").is_none());
        assert!(split.get("foreign_currency_code").is_none());
    }

    /// Route a record to its account id via the pure `route_account`.
    fn source_id_of(c: &FireflyClient, rec: &Extracted) -> String {
        c.route_account(rec)
            .expect("routing should succeed")
            .as_str()
            .to_string()
    }

    // --- routing -----------------------------------------------------------

    #[test]
    fn paypal_credit_funded_routes_to_credit_account() {
        let http = Client::new();
        let fx = fx(&http);
        let c = client(&http, &fx);
        for hint in ["Pay in 4", "PayPal Credit"] {
            let rec = paypal_record(Some(hint), "USD");
            assert_eq!(
                source_id_of(&c, &rec),
                "105",
                "hint {hint:?} should be credit"
            );
        }
    }

    #[test]
    fn paypal_balance_funded_routes_to_balance_account() {
        let http = Client::new();
        let fx = fx(&http);
        let c = client(&http, &fx);
        assert_eq!(
            source_id_of(&c, &paypal_record(Some("Balance"), "USD")),
            "103"
        );
        assert_eq!(source_id_of(&c, &paypal_record(None, "USD")), "103");
    }

    #[test]
    fn banco_dop_routes_to_dop_account() {
        let http = Client::new();
        let fx = fx(&http);
        let c = client(&http, &fx);
        assert_eq!(source_id_of(&c, &banco_record("DOP")), "107");
    }

    #[test]
    fn banco_non_dop_routes_to_usd_account() {
        let http = Client::new();
        let fx = fx(&http);
        let c = client(&http, &fx);
        for cur in ["USD", "EUR", "JPY", "KRW"] {
            assert_eq!(
                source_id_of(&c, &banco_record(cur)),
                "106",
                "currency {cur} → USD acct"
            );
        }
    }

    #[test]
    fn needed_but_unconfigured_account_errors() {
        let http = Client::new();
        let fx = fx(&http);
        // Only the required balance account is configured; everything else None.
        let c = FireflyClient::new(
            &http,
            "http://firefly:8080",
            "tok",
            &fx,
            acct("103"),
            None,
            None,
            None,
            None,
            None,
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
        );
        assert!(
            c.route_account(&paypal_record(Some("Pay in 4"), "USD"))
                .is_err()
        );
        assert!(c.route_account(&banco_record("DOP")).is_err());
        assert!(c.route_account(&banco_record("USD")).is_err());
        assert!(
            c.route_account(&paypal_record(Some("Balance"), "USD"))
                .is_ok()
        );
    }

    // --- transfer booking (statement payments) -----------------------------

    fn transfer(currency: &str, amount: &str) -> crate::validate::ValidatedTransfer {
        match crate::validate::validate_transfer(
            Money::new(
                Amount::parse(amount).unwrap(),
                Currency::parse(currency).unwrap(),
            ),
            NaiveDate::from_ymd_opt(2026, 4, 28).unwrap(),
            "Pago Via App".to_string(),
            format!("bpstmt:{currency}"),
        ) {
            crate::validate::TransferVerdict::Booked(t) => t,
            crate::validate::TransferVerdict::Review { reason } => {
                panic!("transfer should validate: {reason}")
            }
        }
    }

    #[test]
    fn dop_transfer_routes_checking_to_dop_card_and_builds() {
        let http = Client::new();
        let fx = fx(&http);
        let c = client(&http, &fx);
        let t = transfer("DOP", "60999.81");
        let (src, dst) = c.route_transfer_accounts(&t).unwrap();
        assert_eq!(src.as_str(), "202", "DOP checking is the source");
        assert_eq!(dst.as_str(), "107", "DOP card is the destination");

        let json = serde_json::to_value(build_transfer_group(&t, src.as_str(), dst.as_str(), None))
            .unwrap();
        let split = &json["transactions"][0];
        assert_eq!(split["type"], "transfer");
        assert_eq!(split["amount"], "60999.81");
        assert_eq!(split["currency_code"], "DOP");
        assert_eq!(split["source_id"], "202");
        assert_eq!(split["destination_id"], "107");
        assert!(
            split.get("destination_name").is_none(),
            "transfer uses dest id, not name"
        );
        assert!(
            split.get("foreign_amount").is_none(),
            "same-currency transfer, no FX"
        );
    }

    #[test]
    fn usd_transfer_routes_savings_to_usd_card() {
        let http = Client::new();
        let fx = fx(&http);
        let c = client(&http, &fx);
        let (src, dst) = c
            .route_transfer_accounts(&transfer("USD", "2491.46"))
            .unwrap();
        assert_eq!(src.as_str(), "201", "USD savings is the source");
        assert_eq!(dst.as_str(), "106", "USD card is the destination");
    }

    #[test]
    fn submit_transfer_between_builds_explicit_account_group() {
        // The PayPal-payment path supplies source + dest directly (no currency
        // routing); the built group books a same-currency transfer between them.
        let t = transfer("USD", "1300.00");
        let json = serde_json::to_value(build_transfer_group(&t, "1", "105", None)).unwrap();
        let split = &json["transactions"][0];
        assert_eq!(split["type"], "transfer");
        assert_eq!(split["amount"], "1300");
        assert_eq!(split["currency_code"], "USD");
        assert_eq!(split["source_id"], "1", "funding account is the source");
        assert_eq!(
            split["destination_id"], "105",
            "PayPal Credit is the destination"
        );
        assert!(
            split.get("foreign_amount").is_none(),
            "same-currency, no FX"
        );
    }

    // --- Fix 4: transfer currency-agreement guard --------------------------

    #[test]
    fn transfer_source_currency_agreement_pure_check() {
        // Transfer currency equals the source account currency → no mismatch
        // (the destination currency is irrelevant here — a difference is a
        // supported FX case, not a mismatch).
        assert!(transfer_source_currency_mismatch("USD", "USD").is_none());
        assert!(transfer_source_currency_mismatch("usd", "USD").is_none());
        // Source disagrees → mismatch naming the source (→ Review).
        let r = transfer_source_currency_mismatch("USD", "DOP").unwrap();
        assert!(r.contains("source"), "{r}");
    }

    #[test]
    fn cross_currency_transfer_books_foreign_amount_on_destination_leg() {
        // A USD 4000 wire into a EUR account at 0.92 → 3680.00 EUR foreign leg.
        // The source leg books the exact settled USD figure; the EUR estimate
        // rides as foreign_amount/foreign_currency_code (Firefly's cross-currency
        // transfer shape).
        let t = transfer("USD", "4000.00");
        let converted = convert_amount(
            Decimal::from_str("4000.00").unwrap(),
            Decimal::from_str("0.92").unwrap(),
            2,
        );
        let group = build_transfer_group(&t, "127", "8", Some((converted, "EUR")));
        let json = serde_json::to_value(&group).unwrap();
        let split = &json["transactions"][0];

        assert_eq!(split["type"], "transfer");
        assert_eq!(split["amount"], "4000", "source leg = exact settled USD");
        assert_eq!(split["currency_code"], "USD", "source-leg currency");
        assert_eq!(
            split["foreign_amount"], "3680",
            "FX-estimated EUR (4000 × 0.92)"
        );
        assert_eq!(
            split["foreign_currency_code"], "EUR",
            "destination-leg currency"
        );
        assert_eq!(split["source_id"], "127");
        assert_eq!(split["destination_id"], "8");
    }

    #[test]
    fn same_currency_transfer_has_no_foreign_leg() {
        // foreign = None → no foreign_amount/foreign_currency_code on the split.
        let t = transfer("USD", "1300.00");
        let group = build_transfer_group(&t, "127", "106", None);
        let json = serde_json::to_value(&group).unwrap();
        let split = &json["transactions"][0];
        assert_eq!(split["amount"], "1300");
        assert_eq!(split["currency_code"], "USD");
        assert!(split.get("foreign_amount").is_none(), "no FX leg");
        assert!(split.get("foreign_currency_code").is_none());
    }

    #[test]
    fn convert_amount_rounds_to_target_precision() {
        // USD 100 → JPY at 156.0 = 15600 (0 dp, no fractional yen); 4000 × 0.92 = 3680.
        assert_eq!(
            convert_amount(
                Decimal::from_str("100.00").unwrap(),
                Decimal::from_str("156.0").unwrap(),
                0
            ),
            Decimal::from_str("15600").unwrap()
        );
        assert_eq!(
            convert_amount(
                Decimal::from_str("4000.00").unwrap(),
                Decimal::from_str("0.92").unwrap(),
                2
            ),
            Decimal::from_str("3680.00").unwrap()
        );
        // Banker's rounding at the 2-dp midpoint: 1.005 → 1.00 (round half to even).
        assert_eq!(
            convert_amount(Decimal::from_str("1.005").unwrap(), Decimal::ONE, 2),
            Decimal::from_str("1.00").unwrap()
        );
    }

    // --- Phase-2 amount auto-correction decision (pure) --------------------

    fn dec(s: &str) -> Decimal {
        Decimal::from_str(s).unwrap()
    }

    #[test]
    fn correction_within_bound_corrects() {
        // ECB estimate 32.27, billed 33.33 → 3.3% (< 20%) → correct.
        assert_eq!(
            correction_decision(dec("32.27"), dec("32.27"), dec("33.33"), dec("20")),
            CorrectionOutcome::Corrected
        );
    }

    #[test]
    fn correction_already_at_billed_is_noop() {
        // current already == billed (prior run / race) → no-op, idempotent.
        assert_eq!(
            correction_decision(dec("33.33"), dec("32.27"), dec("33.33"), dec("20")),
            CorrectionOutcome::NoOp
        );
        // Trailing-zero difference must not defeat value-equality.
        assert_eq!(
            correction_decision(dec("33.30"), dec("32.27"), dec("33.3"), dec("20")),
            CorrectionOutcome::NoOp
        );
    }

    #[test]
    fn correction_toctou_changed_journal_reviews() {
        // The journal's current amount is neither the estimate we matched nor the
        // billed figure → a human/process changed it → Review, never overwrite.
        match correction_decision(dec("99.99"), dec("32.27"), dec("33.33"), dec("20")) {
            CorrectionOutcome::Review { reason } => {
                assert!(reason.contains("changed since reconcile"), "{reason}")
            }
            other => panic!("expected TOCTOU Review, got {other:?}"),
        }
    }

    #[test]
    fn correction_beyond_bound_reviews() {
        // estimate 100, billed 130 → 30% (> 20%) → Review (a crafted/mis-parsed
        // amount must not silently overwrite the journal).
        match correction_decision(dec("100"), dec("100"), dec("130"), dec("20")) {
            CorrectionOutcome::Review { reason } => {
                assert!(reason.contains("exceeds max"), "{reason}")
            }
            other => panic!("expected bounded-delta Review, got {other:?}"),
        }
        // Exactly at the bound (20%) is allowed.
        assert_eq!(
            correction_decision(dec("100"), dec("100"), dec("120"), dec("20")),
            CorrectionOutcome::Corrected
        );
    }

    #[test]
    fn correction_zero_estimate_reviews() {
        match correction_decision(dec("0"), dec("0"), dec("5.00"), dec("20")) {
            CorrectionOutcome::Review { reason } => assert!(reason.contains("zero"), "{reason}"),
            other => panic!("expected zero-estimate Review, got {other:?}"),
        }
    }

    // --- Phase-2 (c): MCC-derived category on a charge booking -------------

    #[test]
    fn build_group_sets_category_name_only_when_provided() {
        let rec = banco_record("USD");
        let target = usd_target();
        // With a category → category_name present.
        let g = build_group(&rec, "h", "106", &target, Decimal::ONE, Some("Groceries"));
        let split = &serde_json::to_value(&g).unwrap()["transactions"][0];
        assert_eq!(split["category_name"], "Groceries");
        // Without → key omitted (charge books uncategorized).
        let g2 = build_group(&rec, "h", "106", &target, Decimal::ONE, None);
        let split2 = &serde_json::to_value(&g2).unwrap()["transactions"][0];
        assert!(
            split2.get("category_name").is_none(),
            "no category → key omitted"
        );
    }

    /// Seed the per-account target cache so `submit_transfer_between` can read
    /// account currencies without any network I/O.
    fn seed_target(c: &FireflyClient, account: &str, currency: &str) {
        c.account_target.lock().unwrap().insert(
            account.to_string(),
            Target {
                currency: currency.to_string(),
                decimals: 2,
            },
        );
    }

    #[test]
    fn submit_transfer_between_routes_currency_mismatch_to_review() {
        // A USD transfer against a source account that books in DOP must NOT be
        // submitted: the checked path returns CurrencyMismatch (→ Review),
        // reaching no network call (both targets are seeded from the cache).
        let http = Client::new();
        let fx = fx(&http);
        let c = client(&http, &fx);
        seed_target(&c, "1", "DOP"); // source funding account books in DOP
        seed_target(&c, "105", "USD"); // dest (PayPal Credit) books in USD

        let t = transfer("USD", "1300.00");
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let outcome = rt
            .block_on(c.submit_transfer_between(&t, &acct("1"), &acct("105")))
            .expect("a currency mismatch is Ok(CurrencyMismatch), not Err");
        match outcome {
            TransferSubmit::CurrencyMismatch { reason } => {
                assert!(
                    reason.contains("source"),
                    "names the disagreeing leg: {reason}"
                );
            }
            TransferSubmit::Submitted(o) => panic!("expected mismatch, submitted {o:?}"),
        }
    }

    #[test]
    fn resolves_paypal_credit_and_paying_accounts() {
        let http = Client::new();
        let fx = fx(&http);
        let c = client(&http, &fx);
        assert_eq!(
            c.paypal_credit_account().map(AccountId::as_str),
            Some("105")
        );
        assert_eq!(
            c.paying_account_for_last4("0130").map(AccountId::as_str),
            Some("1")
        );
        // An unmapped last-4 → None (the pipeline routes such a payment to Review).
        assert!(c.paying_account_for_last4("9999").is_none());
    }

    #[test]
    fn swift_debtor_map_is_independent_of_paying_map() {
        // Fix 5: the SWIFT debtor and PayPal funding maps are SEPARATE. The
        // SWIFT debtor last-4 4189 resolves only via `swift_debtor_for_last4`
        // (→ 127), and the PayPal funding last-4 0130 only via
        // `paying_account_for_last4` (→ 1); neither leaks into the other.
        let http = Client::new();
        let fx = fx(&http);
        let c = client(&http, &fx);
        assert_eq!(
            c.swift_debtor_for_last4("4189").map(AccountId::as_str),
            Some("127")
        );
        // The SWIFT debtor last-4 is NOT in the PayPal funding map.
        assert!(c.paying_account_for_last4("4189").is_none());
        // The PayPal funding last-4 is NOT in the SWIFT debtor map.
        assert!(c.swift_debtor_for_last4("0130").is_none());
        // An unmapped SWIFT debtor last-4 → None (→ Review).
        assert!(c.swift_debtor_for_last4("9999").is_none());
    }

    #[test]
    fn swift_wire_routes_debtor_last4_to_creditor_bic_accounts() {
        // The SWIFT path resolves source from the debtor IBAN last-4 (4189 → 127)
        // via the DEDICATED SWIFT debtor map and dest from the normalized creditor
        // BIC (CHASUS33 → 1), then builds a same-currency transfer between exactly
        // those account ids.
        let http = Client::new();
        let fx = fx(&http);
        let c = client(&http, &fx);
        let source = c
            .swift_debtor_for_last4("4189")
            .expect("debtor last-4 mapped");
        let dest = c
            .swift_dest_for_bic("CHASUS33")
            .expect("creditor BIC mapped");
        assert_eq!(source.as_str(), "127");
        assert_eq!(dest.as_str(), "1");

        let t = transfer("USD", "2100.00");
        let json = serde_json::to_value(build_transfer_group(
            &t,
            source.as_str(),
            dest.as_str(),
            None,
        ))
        .unwrap();
        let split = &json["transactions"][0];
        assert_eq!(split["type"], "transfer");
        assert_eq!(split["amount"], "2100");
        assert_eq!(split["currency_code"], "USD");
        assert_eq!(split["source_id"], "127", "BPD debtor is the source");
        assert_eq!(
            split["destination_id"], "1",
            "own foreign account is the destination"
        );
        assert!(
            split.get("foreign_amount").is_none(),
            "same-currency, no FX"
        );
    }

    #[test]
    fn resolves_swift_dest_by_bic() {
        let http = Client::new();
        let fx = fx(&http);
        let c = client(&http, &fx);
        assert_eq!(
            c.swift_dest_for_bic("CHASUS33").map(AccountId::as_str),
            Some("1")
        );
        assert_eq!(
            c.swift_dest_for_bic("ABNANL2A").map(AccountId::as_str),
            Some("8")
        );
        // Lookup is case-insensitive (keys are uppercased at parse + lookup).
        assert_eq!(
            c.swift_dest_for_bic("chasus33").map(AccountId::as_str),
            Some("1")
        );
        // An unmapped BIC → None (the pipeline routes such a wire to Review).
        assert!(c.swift_dest_for_bic("DEUTDEFF").is_none());
    }

    #[test]
    fn transfer_with_unconfigured_paying_account_errors() {
        let http = Client::new();
        let fx = fx(&http);
        // Card accounts present, paying accounts absent.
        let c = FireflyClient::new(
            &http,
            "http://firefly:8080",
            "tok",
            &fx,
            acct("103"),
            None,
            Some(acct("106")),
            Some(acct("107")),
            None,
            None,
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
        );
        assert!(c.route_transfer_accounts(&transfer("DOP", "1.00")).is_err());
        assert!(c.route_transfer_accounts(&transfer("USD", "1.00")).is_err());
    }

    // --- conversion / foreign amount ---------------------------------------

    #[test]
    fn same_currency_books_unchanged_without_foreign_fields() {
        let rec = banco_record("USD");
        let target = usd_target();
        let group = build_group(&rec, "h", "106", &target, Decimal::ONE, None);
        let json = serde_json::to_value(&group).unwrap();
        let split = &json["transactions"][0];
        assert_eq!(split["amount"], "1.5");
        assert_eq!(split["currency_code"], "USD");
        assert_eq!(split["source_id"], "106");
        assert!(split.get("foreign_amount").is_none());
        assert!(split.get("foreign_currency_code").is_none());
    }

    #[test]
    fn foreign_currency_books_converted_amount_with_foreign_fields() {
        // JPY 5130 → USD at 0.0064 = 32.832 → 32.83 (2 dp, MidpointNearestEven).
        let mut rec = banco_record("JPY");
        rec.money = Money::new(
            Amount::parse("5130").unwrap(),
            Currency::parse("JPY").unwrap(),
        );
        let rate = Decimal::from_str("0.0064").unwrap();
        let target = usd_target();
        let group = build_group(&rec, "h", "106", &target, rate, None);
        let json = serde_json::to_value(&group).unwrap();
        let split = &json["transactions"][0];

        assert_eq!(split["amount"], "32.83", "converted USD amount, 2 dp");
        assert_eq!(
            split["currency_code"], "USD",
            "books in the account currency"
        );
        assert_eq!(split["foreign_amount"], "5130", "original charge amount");
        assert_eq!(
            split["foreign_currency_code"], "JPY",
            "original charge currency"
        );
        assert_eq!(split["source_id"], "106");
    }

    /// H1/H2: a 0-decimal target currency (JPY) rounds to whole units.
    #[test]
    fn zero_decimal_target_rounds_to_whole_units() {
        // USD 65.33 → JPY at rate 156.0 = 10191.48 → 10191 (0 dp).
        let mut rec = banco_record("USD");
        rec.money = Money::new(
            Amount::parse("65.33").unwrap(),
            Currency::parse("USD").unwrap(),
        );
        let jpy = Target {
            currency: "JPY".to_string(),
            decimals: 0,
        };
        let rate = Decimal::from_str("156.0").unwrap();
        let group = build_group(&rec, "h", "999", &jpy, rate, None);
        let json = serde_json::to_value(&group).unwrap();
        let split = &json["transactions"][0];
        assert_eq!(split["amount"], "10191", "0-dp target → whole units");
        assert_eq!(split["currency_code"], "JPY");
        assert_eq!(split["foreign_currency_code"], "USD");
    }

    /// H1/H2: a `.xx5` midpoint rounds to the nearest EVEN last digit under
    /// MidpointNearestEven (banker's rounding), 2-dp target.
    #[test]
    fn midpoint_rounds_to_nearest_even() {
        // amount 1.005, rate 1 → 1.005 → 1.00 (round half to even: 0 is even).
        let mut rec = banco_record("EUR");
        rec.money = Money::new(
            Amount::parse("1.005").unwrap(),
            Currency::parse("EUR").unwrap(),
        );
        let target = usd_target();
        let group = build_group(&rec, "h", "106", &target, Decimal::ONE, None);
        let json = serde_json::to_value(&group).unwrap();
        assert_eq!(json["transactions"][0]["amount"], "1");

        // amount 1.015, rate 1 → 1.015 → 1.02 (round half to even: 2 is even).
        let mut rec2 = banco_record("EUR");
        rec2.money = Money::new(
            Amount::parse("1.015").unwrap(),
            Currency::parse("EUR").unwrap(),
        );
        let group2 = build_group(&rec2, "h", "106", &target, Decimal::ONE, None);
        let json2 = serde_json::to_value(&group2).unwrap();
        assert_eq!(json2["transactions"][0]["amount"], "1.02");
    }

    // --- account-target parsing --------------------------------------------

    #[test]
    fn parses_account_currency_and_decimals() {
        let body = r#"{"data":{"id":"106","attributes":{"name":"Banco USD","currency_code":"USD","currency_decimal_places":2}}}"#;
        let t = parse_account_target(body).unwrap();
        assert_eq!(t.currency, "USD");
        assert_eq!(t.decimals, 2);
    }

    #[test]
    fn parses_zero_decimal_currency() {
        let body = r#"{"data":{"attributes":{"currency_code":"JPY","currency_decimal_places":0}}}"#;
        let t = parse_account_target(body).unwrap();
        assert_eq!(t.currency, "JPY");
        assert_eq!(t.decimals, 0);
    }

    #[test]
    fn defaults_decimals_to_two_when_absent() {
        let body = r#"{"data":{"attributes":{"currency_code":"EUR"}}}"#;
        assert_eq!(parse_account_target(body).unwrap().decimals, 2);
    }

    #[test]
    fn parse_account_target_errors_when_currency_absent() {
        assert!(parse_account_target(r#"{"data":{"attributes":{}}}"#).is_err());
        assert!(parse_account_target(r#"{"data":{"attributes":{"currency_code":""}}}"#).is_err());
        assert!(parse_account_target("not json").is_err());
    }

    /// A foreign Banco record's rate threads through the public client via a
    /// pre-seeded FX cache (no network for the rate).
    #[test]
    fn seeded_fx_rate_threads_through_client() {
        let http = Client::new();
        let date = NaiveDate::from_ymd_opt(2026, 5, 27).unwrap();
        let fx = FxClient::with_seeded_rate(
            &http,
            "JPY",
            "USD",
            date,
            Decimal::from_str("0.0064").unwrap(),
        );
        let c = client(&http, &fx);
        let mut rec = banco_record("JPY");
        rec.date = date;
        rec.money = Money::new(
            Amount::parse("5130").unwrap(),
            Currency::parse("JPY").unwrap(),
        );
        let account = c.route_account(&rec).unwrap();
        assert_eq!(account.as_str(), "106");
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let rate = rt
            .block_on(c.fx.rate(rec.currency().as_str(), "USD", rec.date))
            .expect("seeded rate, no network");
        let target = usd_target();
        let group = build_group(&rec, "h", account.as_str(), &target, rate, None);
        let json = serde_json::to_value(&group).unwrap();
        assert_eq!(json["transactions"][0]["amount"], "32.83");
        assert_eq!(json["transactions"][0]["foreign_currency_code"], "JPY");
    }

    // --- classifier --------------------------------------------------------

    #[test]
    fn classifier_flags_credit_hints() {
        for hint in [
            "PayPal Credit",
            "Pay Later",
            "Pay in 4",
            "Pay in4",
            "Pay Monthly",
            "credit",
            "  funded by PAYPAL CREDIT  ",
        ] {
            assert!(
                is_paypal_credit_funding(&paypal_record(Some(hint), "USD")),
                "hint {hint:?} should classify as credit"
            );
        }
    }

    #[test]
    fn classifier_rejects_non_credit_hints() {
        for hint in [
            None,
            Some(""),
            Some("   "),
            Some("Balance"),
            Some("Visa ending 1234"),
            Some("bank"),
        ] {
            assert!(
                !is_paypal_credit_funding(&paypal_record(hint, "USD")),
                "hint {hint:?} should NOT classify as credit"
            );
        }
    }

    // --- M3: 422 duplicate detection ---------------------------------------

    #[test]
    fn detects_duplicate_message_in_top_level_message() {
        assert!(is_duplicate_error(
            r#"{"message":"Duplicate of transaction #123.","errors":{}}"#
        ));
    }

    #[test]
    fn detects_duplicate_message_in_field_errors() {
        let body = r#"{"message":"The given data was invalid.","errors":{"transactions.0.description":["Duplicate of transaction #99."]}}"#;
        assert!(is_duplicate_error(body));
    }

    #[test]
    fn non_duplicate_422_is_not_a_duplicate() {
        // A real validation failure must NOT be swallowed as a duplicate.
        assert!(!is_duplicate_error(
            r#"{"message":"The given data was invalid.","errors":{"transactions.0.amount":["The amount is required."]}}"#
        ));
        // A 422 whose body isn't the expected envelope is conservatively a
        // non-duplicate (→ real failure → Review).
        assert!(!is_duplicate_error("not json"));
        assert!(!is_duplicate_error(r#"{"unexpected":true}"#));
    }

    // --- property tests --------------------------------------------------

    use proptest::prelude::*;

    /// Ten-to-the-power for the minor-unit width of a currency, as a `Decimal`.
    fn minor_unit(decimals: u32) -> Decimal {
        // 10^-decimals: e.g. decimals=2 → 0.01, decimals=0 → 1.
        Decimal::new(1, decimals)
    }

    proptest! {
        /// FX rounding reconciliation: the booked (rounded) target amount is
        /// always within one minor unit of the exact (unrounded) conversion.
        #[test]
        fn prop_fx_rounding_within_one_minor_unit(
            // record amount in EUR (a non-USD source so conversion fires),
            amount_cents in 1u64..100_000_000,
            // rate scaled by 1e4, kept positive and bounded,
            rate_e4 in 1u64..2_000_000,
            decimals in 0u32..=2,
        ) {
            let amount = Decimal::new(amount_cents as i64, 2); // e.g. 1234 → 12.34
            let rate = Decimal::new(rate_e4 as i64, 4);        // e.g. 6400 → 0.6400

            let mut rec = banco_record("EUR");
            rec.money = Money::new(
                Amount::parse(&amount.to_string()).unwrap(),
                Currency::parse("EUR").unwrap(),
            );
            let target = Target { currency: "USD".to_string(), decimals };
            let group = build_group(&rec, "h", "106", &target, rate, None);
            let booked = Decimal::from_str(&group.transactions[0].amount).unwrap();

            let exact = amount * rate;
            let diff = (booked - exact).abs();
            // Strictly within one minor unit (round-half-even is at most half a
            // unit off, comfortably inside one unit).
            prop_assert!(
                diff < minor_unit(decimals),
                "booked {} vs exact {} differ by {} >= one minor unit",
                booked, exact, diff,
            );
            // And the booked amount carries no more than `decimals` places.
            prop_assert!(booked.scale() <= decimals);
        }
    }

    // --- transaction-list parsing (reconcile read path) --------------------

    #[test]
    fn parses_tagged_withdrawals_and_pagination() {
        let body = r#"{
          "data": [
            {"id":"100","attributes":{"transactions":[
               {"date":"2026-04-21T00:00:00-04:00","amount":"50.93","currency_code":"USD","description":"JR EAST","external_id":"bpstmt:1","tags":["receipt-ledger"]}
            ]}},
            {"id":"101","attributes":{"transactions":[
               {"date":"2026-04-22T00:00:00-04:00","amount":"9.99","currency_code":"USD","description":"MANUAL ENTRY","tags":["other"]}
            ]}}
          ],
          "meta":{"pagination":{"total_pages":3}}
        }"#;
        let (js, pag, skipped) = parse_transactions_page(body).unwrap();
        assert_eq!(
            js.len(),
            1,
            "only the receipt-ledger-tagged split is returned"
        );
        assert_eq!(skipped, 0);
        assert_eq!(js[0].id, "100");
        assert_eq!(js[0].date, NaiveDate::from_ymd_opt(2026, 4, 21).unwrap());
        assert_eq!(
            js[0].amount.amount.value(),
            Decimal::from_str_exact("50.93").unwrap()
        );
        assert_eq!(js[0].amount.currency.as_str(), "USD");
        assert_eq!(js[0].merchant, "JR EAST");
        assert_eq!(js[0].external_id.as_deref(), Some("bpstmt:1"));
        assert_eq!(pag.total_pages, 3);
    }

    #[test]
    fn negative_booked_amount_is_stored_as_magnitude() {
        // H3: whatever sign Firefly uses, the journal magnitude is positive so it
        // compares cleanly against a non-negative statement Amount.
        let body = r#"{"data":[{"id":"1","attributes":{"transactions":[
            {"date":"2026-04-21","amount":"-50.9300","currency_code":"USD","description":"x","tags":["receipt-ledger"]}
        ]}}],"meta":{"pagination":{"total_pages":1}}}"#;
        let (js, _, _) = parse_transactions_page(body).unwrap();
        assert_eq!(js.len(), 1);
        assert_eq!(
            js[0].amount.amount.value(),
            Decimal::from_str_exact("50.93").unwrap()
        );
    }

    #[test]
    fn empty_list_is_single_page() {
        let (js, pag, skipped) = parse_transactions_page(r#"{"data":[],"meta":{}}"#).unwrap();
        assert!(js.is_empty());
        assert_eq!(skipped, 0);
        assert_eq!(pag.total_pages, 0);
    }

    #[test]
    fn skips_and_counts_unparseable_splits() {
        let body = r#"{"data":[{"id":"1","attributes":{"transactions":[
            {"date":"nope","amount":"1.00","currency_code":"USD","description":"x","tags":["receipt-ledger"]},
            {"date":"2026-04-21","amount":"notnum","currency_code":"USD","description":"y","tags":["receipt-ledger"]},
            {"date":"2026-04-21","amount":"1.00","currency_code":"","description":"z","tags":["receipt-ledger"]}
        ]}}],"meta":{"pagination":{"total_pages":1}}}"#;
        let (js, _, skipped) = parse_transactions_page(body).unwrap();
        assert!(js.is_empty(), "malformed splits are skipped, not fatal");
        assert_eq!(skipped, 3, "skips are counted, not silently dropped");
    }

    #[test]
    fn parses_alias_rules_and_finds_group() {
        let groups = r#"{"data":[{"id":"7","attributes":{"title":"receipt-ledger-aliases"}},{"id":"3","attributes":{"title":"Other"}}]}"#;
        assert_eq!(
            find_rule_group_id(groups, "receipt-ledger-aliases").as_deref(),
            Some("7")
        );
        assert_eq!(
            find_rule_group_id(groups, "RECEIPT-LEDGER-ALIASES").as_deref(),
            Some("7")
        );
        assert_eq!(find_rule_group_id(groups, "nope"), None);

        let rules = r#"{"data":[
          {"attributes":{"triggers":[{"type":"description_contains","value":"JOMPEAME"}],"actions":[{"type":"set_destination_account","value":"Jompeame"}]}},
          {"attributes":{"triggers":[{"type":"description_contains","value":"NAGANO DENTETSU"}],"actions":[{"type":"set_category","value":"x"},{"type":"set_destination_account","value":"Nagano Dentetsu"}]}},
          {"attributes":{"triggers":[{"type":"amount_more","value":"5"}],"actions":[{"type":"set_destination_account","value":"Skip"}]}}
        ]}"#;
        let map = parse_alias_rules(rules).unwrap();
        assert_eq!(
            map.len(),
            2,
            "only rules with a description trigger + set-destination action"
        );
        assert_eq!(map[0], ("jompeame".to_string(), "Jompeame".to_string()));
        assert_eq!(
            map[1],
            ("nagano dentetsu".to_string(), "Nagano Dentetsu".to_string())
        );
    }

    #[test]
    fn firefly_date_rfc3339_or_plain_or_none() {
        assert_eq!(
            parse_firefly_date("2026-04-21T00:00:00-04:00"),
            NaiveDate::from_ymd_opt(2026, 4, 21)
        );
        assert_eq!(
            parse_firefly_date("2026-04-21"),
            NaiveDate::from_ymd_opt(2026, 4, 21)
        );
        assert_eq!(parse_firefly_date("garbage"), None);
    }
}
