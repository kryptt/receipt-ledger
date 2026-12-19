//! Banco Popular Dominicano adapter.
//!
//! Banco Popular sends a Spanish "Notificación de Consumo" whenever a card is
//! charged. Unlike PayPal there is no stable transaction id, so dedup falls back
//! to the composite hash (see [`crate::dedup`]). The notification carries a
//! small table — `Monto | Moneda | Fecha | Comercio | Estatus` (sometimes with
//! an extra `Razón` column) — which we ask the LLM to flatten into JSON, then
//! parse here into [`Extracted`].
//!
//! Three quirks drive the parsing:
//! - the amount is prefixed with a currency code (`EUR$1.50`), which must be
//!   stripped to a bare decimal,
//! - amounts are rendered with a thousands separator (`JPY$5,130.00`), which we
//!   strip in this adapter's parse step BEFORE the [`crate::schema::Amount`]
//!   sanitizing gate so the gate sees a clean decimal (`5130.00`), and
//! - dates are `DD/MM/YYYY`, NOT US `m/d` — `27/05/2026` is 27 May, not an
//!   invalid month. The date format list reflects this.
//!
//! ## Two body shapes, one sender
//!
//! The same sender (`notificaciones@popularenlinea.com`) also delivers a
//! "Confirmación Mensaje Swift Operado" — an outbound international-wire
//! confirmation carrying a SWIFT pacs.008 message. Because adapter selection is
//! sender-only, this adapter must handle BOTH shapes. It disambiguates from the
//! *body* in [`deterministic_extract`](BancoPopularAdapter::deterministic_extract):
//! a SWIFT confirmation ([`swift::try_parse_swift`] matches) is parsed
//! deterministically into an [`Outcome::Transfer`] (BPD debtor account → the
//! user's own foreign account); a normal consumo returns `None` there and falls
//! through UNCHANGED to the LLM `prompt`/`postprocess` path below.
//!
//! A third shape, "Notificación transferencia recibida por canal digital"
//! (money received INTO an own account), is also recognised deterministically
//! and becomes an [`Outcome::Deposit`] — see [`try_parse_recibida`]. Before it
//! was recognised, the consumo LLM path booked it as a card charge.
//!
//! Any other body that lacks the consumo table markers ([`looks_like_consumo`])
//! is an unknown notification type and goes to Review, never to the consumo
//! prompt: that prompt tells the model every mail is a card charge, so it
//! cannot be trusted to classify anything else.

use anyhow::{Context, Result, anyhow, bail};
use chrono::NaiveDate;
use serde_json::Value;

// Banco Popular adapter imports — consumo parsing + SWIFT disambiguation.
use super::parse::{
    extract_common_fields, parse_amount_with, parse_date_with, postprocess_transactions,
    strip_thousands_commas,
};
use super::swift;
use super::{Adapter, DepositRecord, Outcome};
use crate::schema::{Amount, Currency, Direction, Extracted, Money, Source};

/// Sender substring that identifies a Banco Popular consumo notification.
const BANCO_SENDER: &str = "popularenlinea.com";

pub struct BancoPopularAdapter;

impl Adapter for BancoPopularAdapter {
    fn name(&self) -> &'static str {
        "banco_popular"
    }

    fn matches(&self, from_addr: &str) -> bool {
        // Banco Popular: match on the domain substring for consumo + SWIFT.
        from_addr.contains(BANCO_SENDER)
    }

    /// Both a consumo notification and a SWIFT confirmation are real
    /// transactions, so neither is a clean skip. A consumo carries no rigid
    /// pre-LLM marker, so we keep the permissive default (`true`) for it and let
    /// the LLM + validation gates decide; a SWIFT body is likewise a transaction
    /// (handled deterministically in [`deterministic_extract`](Self::deterministic_extract)).
    /// Returning `true` for both ensures the SWIFT body is not skipped before the
    /// deterministic seam runs.
    fn is_transaction(&self, _body: &str) -> bool {
        // Both consumo and SWIFT bodies are genuine transactions; let the
        // deterministic seam and LLM gates decide downstream.
        true
    }

    /// Disambiguate the body shapes this single sender delivers. A SWIFT
    /// pacs.008 confirmation is parsed deterministically into an
    /// [`Outcome::Transfer`] (`Some(Ok(..))`), or `Some(Err(..))` when it looks
    /// like SWIFT but a required field is missing (→ Review). A "transferencia
    /// recibida" becomes an [`Outcome::Deposit`] (or `Some(Err(..))` → Review).
    /// A body without the consumo markers is an unknown notification type →
    /// `Some(Err(..))` (→ Review). Only a consumo returns `None`, falling
    /// through to the LLM `prompt`/`postprocess` path. Pure: no I/O.
    fn deterministic_extract(&self, body: &str) -> Option<Result<Outcome>> {
        if let Some(swift) = swift::try_parse_swift_outcome(body) {
            return Some(swift);
        }
        if let Some(deposit) = try_parse_recibida(body) {
            return Some(deposit.map(Outcome::Deposit));
        }
        if !looks_like_consumo(body) {
            return Some(Err(anyhow!(
                "unrecognised Banco Popular notification (no consumo table markers): not booking it as a card charge"
            )));
        }
        None
    }

    // Banco Popular prompt: Spanish-language consumo extraction (DD/MM/YYYY dates).
    fn prompt(&self, email_text: &str) -> String {
        format!(
            r#"Extraes una transacción de una "Notificación de Consumo" del Banco Popular Dominicano.
Devuelve SOLO un objeto JSON (sin prosa, sin bloques de markdown) con EXACTAMENTE estas claves:

{{
  "amount": string,        // el Monto como decimal puro
  "currency": string,      // código ISO-4217 de 3 letras MAYÚSCULAS
  "direction": "out",      // un consumo es siempre una compra/cargo: "out"
  "date": string,          // la Fecha en ISO YYYY-MM-DD
  "merchant": string,      // el valor de la columna Comercio
  "account_hint": string,  // los últimos 4 dígitos de la tarjeta, p.ej. "4417"
  "status": string,        // "Aprobada" o "Declinada"
  "raw_ref": string        // "" (no hay id de referencia)
}}

La tabla tiene columnas Monto | Moneda | Fecha | Comercio | Estatus (a veces sin
la columna Moneda, o con una columna extra Razón). El Monto viene con un prefijo
de moneda y "$", p.ej. "EUR$1.50", "JPY$5,130.00", "US$65.33", "RD$1,450.00".

MONTO ("amount"):
- Quita el prefijo de moneda Y el signo "$", y quita los separadores de miles
  (comas). Deja un decimal positivo con punto. Ejemplos:
    "EUR$1.50"     -> "1.50"
    "JPY$5,130.00" -> "5130.00"
    "US$65.33"     -> "65.33"
    "RD$1,450.00"  -> "1450.00"

MONEDA ("currency") — SIEMPRE un código ISO-4217 de 3 letras en mayúsculas,
NUNCA el nombre en español. Decide usando el prefijo "XXX$" del Monto Y/O el
nombre de la columna "Moneda":
- prefijo "EUR$"  o  Moneda "Euro"                         -> EUR
- prefijo "JPY$"  o  Moneda "Yen"                          -> JPY
- prefijo "KRW$"  o  Moneda "Won"                          -> KRW
- prefijo "US$"/"USD$" o Moneda "Dólar"/"Dólares"/"Dólar estadounidense" -> USD
- prefijo "RD$"   o  Moneda "Peso"/"Pesos"/"Peso dominicano"             -> DOP
- prefijo "GBP$"  o  Moneda "Libra"/"Libra esterlina"      -> GBP
- Moneda "Franco suizo" -> CHF; "Yuan" -> CNY;
  "Dólar canadiense" -> CAD; "Dólar australiano" -> AUD.
- Si el Monto trae un prefijo ISO claro (p.ej. "JPY$..."), usa ESE código tal
  cual aunque la columna Moneda use otro nombre.

FECHA ("date") — la FUENTE viene en DD/MM/YYYY (día primero, NO mes primero).
Conviértela a ISO YYYY-MM-DD: "27/05/2026" -> "2026-05-27"; "04/03/2026" ->
"2026-03-04" (4 de marzo, no 3 de abril).

ESTATUS ("status") — copia el texto: "Aprobada" si la transacción se aprobó,
"Declinada" si se rechazó/declinó.

ACCOUNT_HINT — los 4 dígitos de "Tarjeta ... terminada en NNNN", p.ej. "4417".

Ejemplos:
- "EUR$64.20  Euro  04/03/2026  Tulip Press Studio  Aprobada"
  -> {{"amount":"64.20","currency":"EUR","date":"2026-03-04","merchant":"Tulip Press Studio","status":"Aprobada","direction":"out","account_hint":"4417","raw_ref":""}}
- "JPY$5,130.00  Yen  12/03/2026  Sakura Ramen House  Aprobada"
  -> {{"amount":"5130.00","currency":"JPY", ...}}
- "KRW$8,700.00  Won  19/03/2026  Hanok Tea Garden  Aprobada"
  -> {{"amount":"8700.00","currency":"KRW", ...}}
- "RD$1,450.00  Peso dominicano  25/03/2026  Colmado La Esquina  Aprobada"
  -> {{"amount":"1450.00","currency":"DOP", ...}}
- "USD$318.40  Dólar  27/03/2026  Velocity Auto Parts  Declinada"
  -> {{"amount":"318.40","currency":"USD","status":"Declinada", ...}}

No inventes valores; si un campo realmente no está presente usa "".

Notificación:
---
{email_text}
---"#
        )
    }

    // Consumo notifications always map 1:1 to transactions (no kind check).
    fn postprocess(&self, llm_json: &Value) -> Result<Outcome> {
        postprocess_transactions(llm_json, parse_one)
    }
}

/// Parse one JSON object into a typed [`Extracted`]. A consumo has no
/// transaction id, so `external_id` is always `None` and `direction` is always
/// `Out`.
/// Parse a single Banco Popular consumo JSON object into an [`Extracted`] record.
fn parse_one(consumo_obj: &Value) -> Result<Extracted> {
    let c = extract_common_fields(
        consumo_obj,
        // Strip the thousands separator HERE, before the sanitizing amount gate,
        // so a legitimately-grouped `5,130.00` becomes a clean `5130.00`.
        |fields| {
            parse_amount_with(fields.get("amount"), strip_thousands_commas)
                .context("parsing `amount`")
        },
        // Day-first DD/MM/YYYY — Banco Popular's date convention.
        |fields| parse_date(fields.get("date")).context("parsing consumo `date`"),
    )?;

    // Banco Popular consumo fields: fixed source + direction, no external id.
    let consumo_money = Money::new(c.amount, c.currency);
    let extracted = Extracted {
        source: Source::BancoPopular,
        external_id: None,
        money: consumo_money,
        direction: Direction::Out,
        date: c.date,
        account_hint: c.account_hint,
        merchant: c.merchant,
        status: c.status,
        raw_ref: c.raw_ref,
    };
    Ok(extracted)
}

/// Whether `body` carries the consumo table headers. Every one of the 460 real
/// consumo notifications in the Processed/Review mailboxes (2026-12-19) has
/// both `Comercio` and `Estatus`; the other notification types (transferencia
/// recibida, SWIFT, apertura de cuenta, statements) have neither.
fn looks_like_consumo(body: &str) -> bool {
    let lower = body.to_lowercase();
    lower.contains("comercio") && lower.contains("estatus")
}

/// Revenue account a "transferencia recibida" deposit is booked from.
pub const RECIBIDA_REVENUE_ACCOUNT: &str = "Transferencia recibida";

/// Try to parse a "Notificación transferencia recibida por canal digital".
///
/// The body (HTML-only in practice) says "…transferencia recibida en su cuenta
/// terminada en NNNN:" followed by a `Monto | Fecha | Canal` table, e.g.
/// `RD $240,000.22 | 28/11/2026 | APP POPULAR`. Dates are day-first and not
/// zero-padded (`11/9/2026` is 11 September).
///
/// Returns `None` when the body is not this notification type, `Some(Err)` when
/// it is but a field does not parse (→ Review), else the deposit. The
/// `external_id` is built from last-4 + date + amount + channel, so the
/// duplicate copies the bank sometimes sends book once. Pure.
#[must_use]
pub fn try_parse_recibida(body: &str) -> Option<Result<DepositRecord>> {
    let cells = text_cells(body);
    let joined = cells.join(" ").to_lowercase();
    if !joined.contains("transferencia recibida") {
        return None;
    }
    Some(parse_recibida(&cells, &joined))
}

fn parse_recibida(cells: &[String], joined: &str) -> Result<DepositRecord> {
    const ACCOUNT_MARKER: &str = "cuenta terminada en ";
    let last4: String = joined
        .split_once(ACCOUNT_MARKER)
        .map(|(_, rest)| rest.chars().take_while(char::is_ascii_digit).collect())
        .unwrap_or_default();
    if last4.len() != 4 {
        bail!("transferencia recibida: no 4-digit '{ACCOUNT_MARKER}NNNN' account");
    }
    let header = cells
        .windows(3)
        .position(|w| {
            w[0].eq_ignore_ascii_case("monto")
                && w[1].eq_ignore_ascii_case("fecha")
                && w[2].eq_ignore_ascii_case("canal")
        })
        .ok_or_else(|| anyhow!("transferencia recibida: no Monto/Fecha/Canal table"))?;
    let [monto, fecha, canal] = cells
        .get(header + 3..header + 6)
        .and_then(|row| <&[String; 3]>::try_from(row).ok())
        .ok_or_else(|| anyhow!("transferencia recibida: table row is incomplete"))?;

    let money = parse_recibida_money(monto)?;
    let date = NaiveDate::parse_from_str(fecha, "%d/%m/%Y")
        .with_context(|| format!("transferencia recibida: Fecha {fecha:?} not D/M/YYYY"))?;
    let channel = canal.split_whitespace().collect::<Vec<_>>().join(" ");
    if channel.is_empty() {
        bail!("transferencia recibida: empty Canal");
    }
    let external_id = format!(
        "bpd-recibida:{last4}:{date}:{}:{}",
        money.amount.value().normalize(),
        channel.to_uppercase().replace(' ', "-")
    );
    Ok(DepositRecord {
        money,
        date,
        description: format!("Transferencia recibida ({channel})"),
        external_id,
        dest_last4: last4,
    })
}

/// `RD $240,000.22` → 240000.22 DOP; `US $5.00` / `USD $5.00` → USD;
/// `EUR $5.00` / `€5.00` → EUR. Any other prefix is an error (→ Review) rather
/// than a guessed currency. Whether it matches the receiving account's own
/// currency is checked at submit time (mismatch → Review).
fn parse_recibida_money(raw: &str) -> Result<Money> {
    let (prefix, figure) = raw
        .split_once('$')
        .or_else(|| {
            raw.split_once('€')
                .map(|(p, f)| (if p.trim().is_empty() { "EUR" } else { p }, f))
        })
        .ok_or_else(|| anyhow!("transferencia recibida: Monto {raw:?} has no '$' or '€'"))?;
    let code = match prefix.trim().to_ascii_uppercase().as_str() {
        "RD" | "DOP" => "DOP",
        "US" | "USD" => "USD",
        "EUR" => "EUR",
        other => bail!("transferencia recibida: unknown currency prefix {other:?} in {raw:?}"),
    };
    let amount = Amount::parse(&strip_thousands_commas(figure.trim()))
        .map_err(|e| anyhow!("transferencia recibida: Monto {raw:?} rejected: {e}"))?;
    let currency = Currency::parse(code).map_err(|e| anyhow!("currency {code}: {e}"))?;
    Ok(Money::new(amount, currency))
}

/// Split a body (HTML or its plain-text rendering) into its trimmed, non-empty
/// text cells: tags, newlines and tabs are cell boundaries; `&nbsp;` is a
/// space. Enough for the bank's fixed table layout; not a general HTML parser.
fn text_cells(body: &str) -> Vec<String> {
    let mut cells = Vec::new();
    let mut cell = String::new();
    let mut in_tag = false;
    for ch in body.replace("&nbsp;", " ").chars() {
        match ch {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            _ if in_tag => continue,
            '\n' | '\r' | '\t' => {}
            c => {
                cell.push(c);
                continue;
            }
        }
        let trimmed = cell.trim();
        if !trimmed.is_empty() {
            cells.push(trimmed.to_string());
        }
        cell.clear();
    }
    let trimmed = cell.trim();
    if !trimmed.is_empty() {
        cells.push(trimmed.to_string());
    }
    cells
}

/// Accept ISO `YYYY-MM-DD` first, then Banco Popular's `DD/MM/YYYY`. Crucially
/// `%d/%m/%Y` (day-first), NOT US `%m/%d/%Y` — `27/05/2026` is 27 May.
fn parse_date(v: Option<&Value>) -> Result<NaiveDate> {
    const FORMATS: &[&str] = &["%Y-%m-%d", "%d/%m/%Y"];
    parse_date_with(v, FORMATS)
}

/// BPD-consumo fixture data for unit and integration tests.
#[doc(hidden)]
pub mod fixtures {
    use serde_json::{Value, json};

    /// JSON a correct model returns for an APPROVED consumo (the autoforward
    /// fixture): `EUR$1.50  Euro  27/05/2026  Example Cafe Amsterdam  Aprobada`.
    pub fn approved_json() -> Value {
        json!({
            "amount": "1.50",
            "currency": "EUR",
            "direction": "out",
            "date": "27/05/2026",
            "merchant": "Example Cafe Amsterdam",
            "account_hint": "1234",
            "status": "Aprobada",
            "raw_ref": ""
        })
    }
}

// -- BPD consumo adapter unit tests --
#[cfg(test)]
mod tests {
    use super::fixtures::approved_json;
    use super::*;
    use crate::adapters::test_support::{
        assert_books_clean, assert_money, assert_reviews, assert_transaction_count,
        single_transaction as one,
    };
    use serde_json::json;

    #[test]
    fn matches_banco_sender() {
        assert!(BancoPopularAdapter.matches("notificaciones@popularenlinea.com"));
        assert!(BancoPopularAdapter.matches("<notificaciones@popularenlinea.com>"));
        assert!(!BancoPopularAdapter.matches("service@paypal.com"));
    }

    /// A SWIFT confirmation body shares the consumo sender, so it must be
    /// disambiguated in `deterministic_extract` and yield a Transfer.
    fn swift_body() -> &'static str {
        "Confirmacion Mensaje Swift Operado\n\
       MX Input : pacs.008.001.08 FIToFICustomerCreditTransfer\n\
             <UETR>5dd60267-659f-446e-92c4-c1540b8f8253</UETR>\n\
             <IntrBkSttlmAmt Ccy=\"USD\">2100.00</IntrBkSttlmAmt>\n\
             <IntrBkSttlmDt>2026-05-29</IntrBkSttlmDt>\n\
             <DbtrAcct><Id><Othr><Id>DO96BPDO00000000000802394189</Id></Othr></Id></DbtrAcct>\n\
             <CdtrAgt><FinInstnId><BICFI>CHASUS33XXX</BICFI></FinInstnId></CdtrAgt>\n\
             <Cdtr><Nm>RODOLFO HANSEN</Nm></Cdtr>\n"
    }

    /// A plain-text consumo body (NOT the LLM JSON) — the input the pipeline
    /// hands `deterministic_extract`. It must NOT be classified as SWIFT.
    fn consumo_body() -> &'static str {
        "Notificación de Consumo\n\
         Monto  Moneda  Fecha  Comercio  Estatus\n\
         EUR$1.50  Euro  27/05/2026  Example Cafe Amsterdam  Aprobada\n\
         Tarjeta terminada en 1234"
    }

    /// Real (name-redacted) prod body, received 2026-11-28, that the consumo
    /// LLM path booked as a 240,000.22 DOP card charge on the VISA.
    const RECIBIDA_HTML: &str =
        include_str!("../../tests/fixtures/banco_popular_transferencia_recibida.html");

    fn recibida(body: &str) -> DepositRecord {
        match BancoPopularAdapter
            .deterministic_extract(body)
            .expect("recibida body -> Some")
            .expect("recibida parses")
        {
            Outcome::Deposit(d) => d,
            other => panic!("expected deposit, got {other:?}"),
        }
    }

    #[test]
    fn transferencia_recibida_is_a_deposit_not_a_consumo() {
        let d = recibida(RECIBIDA_HTML);
        assert_eq!(d.dest_last4, "4476");
        assert_eq!(
            d.money.amount.value(),
            crate::test_support::dec("240000.22")
        );
        assert_eq!(d.money.currency.as_str(), "DOP");
        assert_eq!(d.date, NaiveDate::from_ymd_opt(2026, 11, 28).unwrap());
        assert_eq!(d.description, "Transferencia recibida (APP POPULAR)");
        assert_eq!(
            d.external_id,
            "bpd-recibida:4476:2026-11-28:240000.22:APP-POPULAR"
        );
    }

    #[test]
    fn recibida_date_is_day_first_and_unpadded() {
        // The 2026-09-11 mail renders its date as `11/9/2026`.
        let body = RECIBIDA_HTML.replace("28/11/2026", "11/9/2026");
        assert_eq!(
            recibida(&body).date,
            NaiveDate::from_ymd_opt(2026, 9, 11).unwrap()
        );
    }

    #[test]
    fn duplicate_recibida_copies_share_an_external_id() {
        // The bank sent the 2026-09-11 and 2026-10-25 notifications twice; the
        // copies differ only in delivery, so they must dedup to one booking.
        let body = RECIBIDA_HTML.replace("RD&nbsp;$240,000.22", "RD&nbsp;$20,000.32");
        assert_eq!(recibida(&body).external_id, recibida(&body).external_id);
        assert_ne!(
            recibida(&body).external_id,
            recibida(RECIBIDA_HTML).external_id
        );
    }

    #[test]
    fn recibida_plain_text_rendering_parses_too() {
        // The mail-parser HTML→text fallback renders the table as lines.
        let body = "Le informamos los detalles de la transacción de transferencia \
                    recibida en su cuenta terminada en 4476:\n\
                    Monto\tFecha\tCanal\nRD $1,100.00\t17/10/2026\tAPP POPULAR\n";
        let d = recibida(body);
        assert_eq!(
            d.external_id,
            "bpd-recibida:4476:2026-10-17:1100:APP-POPULAR"
        );
    }

    #[test]
    fn recibida_currency_comes_from_the_amount_prefix() {
        for (monto, ccy) in [
            ("RD&nbsp;$1,000.00", "DOP"),
            ("US&nbsp;$1,000.00", "USD"),
            ("EUR&nbsp;$1,000.00", "EUR"),
            ("€1,000.00", "EUR"),
            ("EUR €1,000.00", "EUR"),
        ] {
            let body = RECIBIDA_HTML
                .replace("RD&nbsp;$240,000.22", monto)
                .replace("terminada en 4476", "terminada en 7104");
            let d = recibida(&body);
            assert_eq!(d.money.currency.as_str(), ccy, "{monto}");
            assert_eq!(d.money.amount.value(), crate::test_support::dec("1000"));
            assert_eq!(d.dest_last4, "7104");
        }
    }

    #[test]
    fn malformed_recibida_goes_to_review_not_consumo() {
        let no_table = "transferencia recibida en su cuenta terminada en 4476";
        let bad_ccy = RECIBIDA_HTML.replace("RD&nbsp;$", "GBP&nbsp;$");
        let no_acct = RECIBIDA_HTML.replace("terminada en 4476", "terminada en");
        for body in [no_table, bad_ccy.as_str(), no_acct.as_str()] {
            let r = BancoPopularAdapter
                .deterministic_extract(body)
                .expect("recibida-shaped body must not reach the LLM");
            assert!(r.is_err(), "expected Err (→ Review), got {r:?}");
        }
    }

    #[test]
    fn unknown_notification_type_goes_to_review_not_consumo() {
        // e.g. "Apertura de cuenta": no consumo table, no SWIFT, no recibida.
        let body = "Estimado(a): JANE DOE\nNos place informarte que tu CUENTA DE \
                    AHORRO EN EUROS está activa.";
        let r = BancoPopularAdapter
            .deterministic_extract(body)
            .expect("unknown type must not fall through to the consumo LLM path");
        assert!(r.is_err());
    }

    #[test]
    fn deterministic_extract_takes_over_swift_body() {
        // A SWIFT confirmation -> Some(Ok(Transfer)); the consumo's LLM path is
        // bypassed for it.
        // Verify SWIFT disambiguation via the BPD adapter entry point.
        let outcome = BancoPopularAdapter
            .deterministic_extract(swift_body())
            .expect("SWIFT body -> Some")
            .expect("the sample parses");
        match outcome {
            Outcome::Transfer(transfer) => {
                assert_eq!(
                    transfer.source,
                    crate::adapters::SourceHint::SwiftDebtorLast4("4189".to_string())
                );
                let expected_uetr = "swift:5dd60267-659f-446e-92c4-c1540b8f8253";
                assert_eq!(transfer.external_id, expected_uetr);
            }
            other => panic!("expected transfer, got {other:?}"),
        }
    }

    #[test]
    fn deterministic_extract_passes_through_consumo_to_llm() {
        // A normal consumo body -> None, so the pipeline uses the LLM prompt path
        // (UNCHANGED). SWIFT handling never touches the consumo route.
        assert!(
            BancoPopularAdapter
                .deterministic_extract(consumo_body())
                .is_none()
        );
    }

    #[test]
    fn approved_consumo_postprocesses_and_books() {
        let e = one(BancoPopularAdapter.postprocess(&approved_json()).unwrap());
        // Consumo: verify source tag and id-less dedup.
        assert_eq!(e.source, Source::BancoPopular);
        assert_eq!(e.external_id, None);
        assert_money(&e, "1.50", "EUR");
        assert_eq!(e.direction, Direction::Out);
        assert_eq!(e.merchant, "Example Cafe Amsterdam");
        assert_eq!(e.account_hint.as_deref(), Some("1234"));

        // Consumo booking gate: source preserved, no external id.
        let booked = assert_books_clean(e);
        assert_eq!(booked.as_extracted().source, Source::BancoPopular);
        assert_eq!(booked.as_extracted().external_id, None);
    }

    #[test]
    fn declined_consumo_routes_to_review() {
        // Mutate the approved fixture to simulate a Declinada response.
        let mut declined = approved_json();
        declined["status"] = json!("Declinada");
        declined["amount"] = json!("49.08");
        declined["merchant"] = json!("Example Shop B.V.");
        let record = one(BancoPopularAdapter.postprocess(&declined).unwrap());
        assert_reviews(record);
    }

    #[test]
    fn date_is_day_first_not_us_month_first() {
        // 27/05/2026: day 27 > 12, so this is unambiguously DD/MM. A US m/d
        // parser would reject it (month 27 invalid) -- assert the correct day.
        let e = one(BancoPopularAdapter.postprocess(&approved_json()).unwrap());
        assert_eq!(e.date, NaiveDate::from_ymd_opt(2026, 5, 27).unwrap());
    }

    #[test]
    fn strips_currency_prefix_when_model_leaves_it() {
        // Defensive: a model that fails to strip "EUR$" leaves a non-decimal
        // amount, which must error rather than book a garbage figure.
        let mut v = approved_json();
        v["amount"] = json!("EUR$1.50");
        assert!(BancoPopularAdapter.postprocess(&v).is_err());
    }

    /// Build a variant of `approved_json()` with the given currency, amount, and
    /// merchant, and postprocess it. Shared by the thousands-separator, JPY, and
    /// KRW tests.
    fn postprocess_with_currency(currency: &str, amount: &str, merchant: &str) -> Extracted {
        let mut v = approved_json();
        v["currency"] = json!(currency);
        v["amount"] = json!(amount);
        v["merchant"] = json!(merchant);
        one(BancoPopularAdapter.postprocess(&v).unwrap())
    }

    #[test]
    fn strips_thousands_separator_in_adapter() {
        // The adapter strips the thousands comma BEFORE the amount gate, so a
        // legitimately-grouped figure books cleanly even if the model leaves it.
        let e = postprocess_with_currency("JPY", "5,130.00", "Example Ramen Tokyo");
        assert_money(&e, "5130.00", "JPY");
    }

    #[test]
    fn accepts_transactions_wrapper() {
        // BPD consumo: the {"transactions": [...]} envelope must be unwrapped.
        let wrapped = json!({ "transactions": [approved_json()] });
        assert_transaction_count(BancoPopularAdapter.postprocess(&wrapped).unwrap(), 1);
    }

    /// The model maps "Moneda" = "Yen" (rendered `JPY$5,130.00`) to ISO "JPY".
    /// We assert the postprocessed record carries currency "JPY" and the bare
    /// decimal amount (the model strips the prefix + thousands separator).
    #[test]
    fn yen_row_postprocesses_with_jpy_currency() {
        let e = postprocess_with_currency("JPY", "5130.00", "Example Ramen Tokyo");
        assert_money(&e, "5130.00", "JPY");
        // JPY is a known currency, so an approved row books.
        assert_books_clean(e);
    }

    /// The model maps "Moneda" = "Won" (rendered `KRW$8,700.00`) to ISO "KRW".
    #[test]
    fn won_row_postprocesses_with_krw_currency() {
        let e = postprocess_with_currency("KRW", "8700.00", "Example Bibimbap Seoul");
        assert_money(&e, "8700.00", "KRW");
        assert_books_clean(e);
    }

    // --- consumo date format properties ------------------------------------

    use proptest::prelude::*;

    proptest! {
        /// Banco Popular dates are day-first (`%d/%m/%Y`): a `DD/MM/YYYY` source
        /// must parse to exactly that day/month, never the US month-first
        /// interpretation. Generates day > 12 so the two interpretations differ
        /// (a US parser would reject month > 12).
        #[test]
        fn prop_date_is_day_first(day in 13u32..=28, month in 1u32..=12, year in 2020i32..=2030) {
            let mut v = approved_json();
            v["date"] = json!(format!("{day:02}/{month:02}/{year}"));
            let e = one(BancoPopularAdapter.postprocess(&v).unwrap());
            prop_assert_eq!(e.date, NaiveDate::from_ymd_opt(year, month, day).unwrap());
        }
    }
}
