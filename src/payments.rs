//! Tickets for a broadcast (the `live_payments` package, with Payments). Someone asks to buy a ticket on the public watch
//! page: a `LiveTicket` waits as Pending while its payment is asked of the payment account Live Settings name; the payment
//! taken makes the ticket Paid and mints its one viewing link, sent to its buyer. The link is the ticket: a priced
//! broadcast admits no one without one (`session::viewer`).
//!
//! Payments' operations are called through the platform's gate in the ticket's transaction as Live (the `uses` of
//! `packages/live_payments/package.yaml`), the payment once per ticket (the key is the ticket). Payments' events are
//! claimed under the ticket's row lock: only a Pending ticket moves, so an event delivered twice mints nothing twice.

use crate::{doc_id, links, s, session, settings, ts};
use async_trait::async_trait;
use chrono::{Duration, Utc};
use ferrum_kernel::capability::Invocation;
use ferrum_kernel::messages::{self, Message, Recipient};
use ferrum_kernel::outbox::Event;
use ferrum_kernel::{Ctx, Doc, DocHook, Error, EventSink, HookCtx, Kernel, Result, Tx};
use serde_json::{Value, json};
use uuid::Uuid;

pub(crate) const PACKAGE: &str = "live_payments";

/// Payments' operations Live Tickets uses: each declared in its package with the versions it was built for.
pub(crate) const CREATE: &str = "payments.payment_intent.create";
pub(crate) const READ: &str = "payments.payment_intent.read";
pub(crate) const REFUND: &str = "payments.payment_intent.refund";
pub(crate) const ACCOUNT: &str = "payments.payment_account.read";
pub(crate) const REFUND_READ: &str = "payments.payment_refund.read";

/// How long a ticket's payment page stays open, unless the account's provider needs it open longer.
const PAGE_MINUTES: i64 = 30;
/// Pending tickets of one broadcast made within `WAITING_MINUTES` beyond which no new one is asked for: the route is public, and
/// each ticket asks Payments for a payment, so one visitor with many addresses cannot make an unbounded number.
const MOST_WAITING: i64 = 50;
const WAITING_MINUTES: i32 = 15;
/// A paid ticket's link is made again at most this often (a buyer who lost it asks for a ticket again).
const RESEND_MINUTES: i64 = 60;
/// A payment still open to the payer, or being taken.
const LIVE: [&str; 4] = ["Open", "Awaiting Payer", "Processing", "Authorized"];

/// A broadcast's ticket price as the doc holds it, when it asks one: only where Live Tickets is installed (the field is its own).
pub(crate) fn price(doc: &Doc) -> Option<String> {
    let v = doc.get("lpay_price")?;
    let text = v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string());
    text.trim().parse::<f64>().ok().filter(|p| *p > 0.0).map(|_| text.trim().to_string())
}

/// Payments' operation `capability` on `input`, as Live, in `tx`, once per `key` when one is given: its result.
async fn call(k: &Kernel, ctx: &Ctx, tx: &mut Tx, capability: &str, input: Value, key: Option<String>) -> Result<Value> {
    let mut inv = Invocation::new(capability, input);
    if let Some(key) = key {
        inv = inv.key(key);
    }
    Ok(k.call_tx(&crate::keys::handle()?, ctx, tx, &inv).await?.result)
}

/// A gate answer as a record.
fn doc_of(v: Value) -> Doc {
    v.as_object().cloned().unwrap_or_default()
}

/// The currency code and the least minutes a payment page stays open, of a payment account: read through Payments' own
/// operation (never its connection or its table); the code is read off ERP's Currency record the account names.
async fn account_terms(k: &Kernel, sys: &Ctx, tx: &mut Tx, account: Uuid) -> Result<(Option<String>, i64)> {
    let acc = doc_of(call(k, sys, tx, ACCOUNT, json!({"id": account}), None).await?);
    let code = match crate::id(&acc, "currency") {
        Some(c) => k.get_tx(sys, tx, "Currency", c, false).await?.get("code").and_then(Value::as_str).map(str::to_string),
        None => None,
    };
    Ok((code, acc.get("min_page_minutes").and_then(Value::as_i64).unwrap_or(0)))
}

/// What a refused watcher is told when the broadcast sells tickets: its price and currency. None when it sells none here.
pub(crate) async fn offer(k: &Kernel, sys: &Ctx, tx: &mut Tx, set: &settings::Settings, doc: &Doc) -> Result<Option<Value>> {
    let (Some(price), Some(account)) = (price(doc), set.link("lpay_payment_account")) else { return Ok(None) };
    if !matches!(s(doc, "status"), Some("Scheduled" | "Live")) {
        return Ok(None);
    }
    let (currency, _) = account_terms(k, sys, tx, account).await?;
    Ok(Some(json!({"price": price, "currency": currency})))
}

fn email_ok(e: &str) -> bool {
    let Some((local, domain)) = e.split_once('@') else { return false };
    e.len() <= 254
        && !local.is_empty()
        && domain.contains('.')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
        && !e.chars().any(|c| c.is_whitespace() || c.is_control() || c == '<' || c == '>' || c == ',' || c == ';')
        && !domain.contains('@')
}

/// Someone asks to buy a ticket (`POST broadcasts/{id}/ticket {email}`, public): `(status, answer)`. The answer is the
/// payment page's address and nothing else: no address or secret of a link is ever given here.
pub(crate) async fn buy(k: &Kernel, tenant: Uuid, id: Uuid, email: Option<&str>) -> Result<(u16, Value)> {
    let none = || (404, json!({"message": "no tickets are sold for this broadcast"}));
    let sys = session::system(k, tenant).await?;
    if !sys.schema.packages.iter().any(|p| p == PACKAGE) {
        return Ok(none());
    }
    let mut tx = k.db.tenant_tx(tenant).await?;
    let set = settings::load(k, &sys, &mut tx).await?;
    // One buyer at a time on this broadcast: two who ask together for one address make one ticket.
    let doc = match crate::broadcast::lock(k, &sys, &mut tx, id).await {
        Ok(doc) => doc,
        Err(Error::NotFound(_)) => return Ok(none()),
        Err(e) => return Err(e),
    };
    let (Some(amount), Some(account)) = (price(&doc), set.link("lpay_payment_account")) else { return Ok(none()) };
    if !matches!(s(&doc, "status"), Some("Scheduled" | "Live")) {
        return Ok(none());
    }
    let email = email
        .map(|e| e.trim().to_lowercase())
        .filter(|e| email_ok(e))
        .ok_or_else(|| Error::field("email", "an email address, where the ticket's link is sent"))?;
    let known: Option<(Uuid, String, Option<String>)> = sqlx::query_as(
        "select id, status, intent from e_live_ticket where tenant_id = $1 and broadcast = $2 and lower(buyer_email) = $3 and status in ('Pending', 'Paid') \
         order by (status = 'Paid') desc, created_at limit 1",
    )
    .bind(tenant)
    .bind(id)
    .bind(&email)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some((ticket_id, status, intent)) = known {
        if status == "Paid" {
            resend(k, &sys, &mut tx, &doc, ticket_id, &email).await?;
            tx.commit().await?;
            return Ok((409, json!({"message": "a ticket for this address is already paid: its link was sent there"})));
        }
        // A Pending ticket whose payment is still payable is the one asked for again.
        if let Some(intent) = intent.and_then(|i| i.parse::<Uuid>().ok()) {
            let payment = doc_of(call(k, &sys, &mut tx, READ, json!({"id": intent}), None).await?);
            let status = s(&payment, "status").unwrap_or_default();
            if status == "Captured" {
                return Ok((409, json!({"message": "this ticket is paid: its link follows by email"})));
            }
            if LIVE.contains(&status) && payment.get("closing").is_none_or(Value::is_null) {
                let pay_url = payment.get("pay_url").cloned().unwrap_or(Value::Null);
                tx.commit().await?;
                return Ok((200, json!({"pay_url": pay_url})));
            }
        }
        // Its payment ended or was never made: the ticket lapses and a new one is asked for.
        k.set_values_tx(&sys, &mut tx, "LiveTicket", ticket_id, json!({"status": "Lapsed"}).as_object().cloned().unwrap_or_default()).await?;
    }
    let waiting: i64 = sqlx::query_scalar(
        "select count(*) from e_live_ticket where tenant_id = $1 and broadcast = $2 and status = 'Pending' and created_at > now() - make_interval(mins => $3)",
    )
    .bind(tenant)
    .bind(id)
    .bind(WAITING_MINUTES)
    .fetch_one(&mut *tx)
    .await?;
    if waiting >= MOST_WAITING {
        return Ok((429, json!({"message": "many tickets are being asked for just now: try again in a few minutes"})));
    }
    let (currency, minimum) = account_terms(k, &sys, &mut tx, account).await?;
    let values = json!({"broadcast": id, "buyer_email": email, "amount": amount, "currency": currency, "status": "Pending"});
    let ticket = doc_id(&k.insert_tx(&sys, &mut tx, "LiveTicket", values.as_object().cloned().unwrap_or_default()).await?)?;
    let until = crate::now() + Duration::minutes(PAGE_MINUTES.max(minimum));
    let watch = watch_address(k, &mut tx, tenant, id).await?;
    let values = json!({
        "account": account, "amount": amount, "source_entity": "LiveTicket", "source_id": ticket.to_string(), "purpose": "ticket",
        "payer_email": email, "description": s(&doc, "title").unwrap_or("Ticket").chars().take(200).collect::<String>(),
        "return_url": watch, "expires_at": ts(until),
    });
    let made = call(k, &sys, &mut tx, CREATE, json!({"values": values}), Some(format!("ticket:{ticket}"))).await?;
    let intent = made["id"].as_str().ok_or_else(|| Error::internal("Payments answered without its id"))?.to_string();
    let mut v = Doc::new();
    v.insert("intent".into(), json!(intent));
    v.insert("currency".into(), json!(currency));
    k.set_values_tx(&sys, &mut tx, "LiveTicket", ticket, v).await?;
    let pay_url = made.get("pay_url").cloned().unwrap_or(Value::Null);
    tx.commit().await?;
    Ok((200, json!({"pay_url": pay_url})))
}

/// The public watch address of a broadcast (no link in it), where the payer comes back to.
async fn watch_address(k: &Kernel, tx: &mut Tx, tenant: Uuid, id: Uuid) -> Result<Option<String>> {
    let Some(base) = k.link_base(tenant).await else { return Ok(None) };
    let slug: String = sqlx::query_scalar("select slug from tenant where id = $1").bind(tenant).fetch_one(&mut **tx).await?;
    Ok(Some(format!("{}/api/site/{slug}/live/watch/{id}", base.trim_end_matches('/'))))
}

/// A paid ticket's buyer asks again: a new link is made and sent, at most once an hour (the last link's age says when).
/// The old link is not revoked: anyone who knows an address could otherwise end a buyer's viewing.
async fn resend(k: &Kernel, sys: &Ctx, tx: &mut Tx, broadcast: &Doc, ticket: Uuid, email: &str) -> Result<()> {
    let recent: bool = sqlx::query_scalar(
        "select exists (select 1 from e_live_ticket t join e_broadcast_link l on l.tenant_id = t.tenant_id and l.id = t.link \
         where t.tenant_id = $1 and t.id = $2 and l.created_at > now() - make_interval(mins => $3::int))",
    )
    .bind(sys.tenant)
    .bind(ticket)
    .bind(RESEND_MINUTES as i32)
    .fetch_one(&mut **tx)
    .await?;
    if recent || !matches!(s(broadcast, "status"), Some("Scheduled" | "Live")) {
        return Ok(());
    }
    let link = mint(k, sys, tx, broadcast, ticket, email).await?;
    let mut v = Doc::new();
    v.insert("link".into(), json!(link));
    k.set_values_tx(sys, tx, "LiveTicket", ticket, v).await
}

/// One viewing link for the ticket, sent to its buyer in this transaction (the platform's outbox sends it once the
/// transaction commits): the link's id.
async fn mint(k: &Kernel, sys: &Ctx, tx: &mut Tx, broadcast: &Doc, ticket: Uuid, email: &str) -> Result<Uuid> {
    // Until the broadcast has begun, and a day beyond it (links last whole days: at least one, at most the most).
    let start = crate::time(broadcast, "planned_start");
    let days = start.map_or(1, |t| (t - Utc::now()).num_seconds().max(0) / 86_400 + 1).clamp(1, 90);
    let made = links::issue(k, sys, tx, broadcast, "Viewer", &json!({"label": format!("Ticket {email}"), "days": days})).await?;
    let link: Uuid = made["link"].as_str().and_then(|l| l.parse().ok()).ok_or_else(|| Error::internal("a link without its id"))?;
    let secret = made["secret"].as_str().unwrap_or_default();
    let address = match made["url"].as_str() {
        Some(url) => url.to_string(),
        // No public address is known: the path the buyer's own host serves it at.
        None => format!("/live/watch/{}#k={secret}", doc_id(broadcast)?),
    };
    let starts = start.map(|t| t.format("%a %-d %b %Y, %H:%M UTC").to_string()).unwrap_or_default();
    let m = Message {
        template: "live.ticket_link".into(),
        entity: Some("LiveTicket".into()),
        record: Some(ticket),
        to: vec![Recipient::address(email)],
        values: json!({"title": s(broadcast, "title"), "link": address, "starts": starts}).as_object().cloned().unwrap_or_default(),
        // The link is a secret: sealed while it waits, never kept in what is recorded of the message.
        secret: vec!["link".into()],
        ..Default::default()
    };
    messages::send(k, tx, sys, &m).await?;
    Ok(link)
}

/// Payments' events about tickets: a hint, never the answer. Each says only that a ticket's payment changed; the payment is
/// read under the ticket's row lock and the ticket moved by what it reads now.
pub struct TicketEvents;

#[async_trait]
impl EventSink for TicketEvents {
    async fn on_event(&self, k: &Kernel, ev: &Event) -> Result<()> {
        let topic = ev.topic.strip_prefix("payments.").unwrap_or_default();
        let named = |field: &str| ev.payload.get(field).and_then(Value::as_str);
        let refund = matches!(topic, "refund_succeeded" | "refund_failed" | "refund_reversed");
        // A payment's events say its purpose; a refund's say what the payment was for.
        let ours = named("source_entity") == Some("LiveTicket") && (refund || named("purpose") == Some("ticket"));
        if !ours || !(refund || matches!(topic, "intent_captured" | "intent_capture_reversed" | "intent_expired" | "intent_failed" | "intent_voided")) {
            return Ok(());
        }
        let schema = k.registry.schema(ev.tenant_id).await?;
        if !schema.packages.iter().any(|p| p == PACKAGE) {
            return Ok(());
        }
        let Some(ticket) = named("source_id").and_then(|t| t.parse::<Uuid>().ok()) else { return Ok(()) };
        let ctx = Ctx::system(ev.tenant_id, schema);
        ferrum_kernel::with_retry(|| async {
            let mut tx = k.db.tenant_tx(ev.tenant_id).await?;
            if refund {
                follow_refund(k, &ctx, &mut tx, ticket).await?;
            } else {
                follow(k, &ctx, &mut tx, ticket).await?;
            }
            tx.commit().await?;
            Ok(())
        })
        .await
    }
}

/// Moves a ticket whose money is being returned by its refund as Payments reads it now (never by the event): Succeeded, the
/// ticket is Refunded and the buyer told, once; Failed, Declined or Reversed, it stays `Being Returned` and says why, for a
/// person to settle in Payments. A refund that is not the ticket's own, or still on its way, changes nothing.
async fn follow_refund(k: &Kernel, sys: &Ctx, tx: &mut Tx, ticket: Uuid) -> Result<()> {
    let row: Option<(String, String, Uuid, Option<String>, Option<String>, Option<String>)> =
        sqlx::query_as("select status, buyer_email, broadcast, intent, refund, refund_problem from e_live_ticket where tenant_id = $1 and id = $2 for update")
            .bind(sys.tenant)
            .bind(ticket)
            .fetch_optional(&mut **tx)
            .await?;
    let Some((status, buyer, broadcast, intent, refund, problem)) = row else { return Ok(()) };
    let (Some(intent), Some(refund)) = (intent, refund.and_then(|r| r.parse::<Uuid>().ok())) else { return Ok(()) };
    if status != "Being Returned" {
        return Ok(());
    }
    let asked = doc_of(call(k, sys, tx, REFUND_READ, json!({"id": refund}), None).await?);
    if s(&asked, "intent") != Some(intent.as_str()) {
        return Ok(());
    }
    let mut v = Doc::new();
    match s(&asked, "status").unwrap_or_default() {
        "Succeeded" => {
            let doc = k.get_tx(sys, tx, "Broadcast", broadcast, false).await?;
            v.insert("status".into(), json!("Refunded"));
            v.insert("refund_problem".into(), Value::Null);
            tell_returned(k, sys, tx, ticket, &buyer, &doc, asked.get("amount").cloned().unwrap_or(Value::Null), "has been returned").await?;
        }
        bad @ ("Failed" | "Declined" | "Reversed") => {
            let why = format!("The refund {}{}", bad.to_lowercase(), s(&asked, "last_refusal").map(|r| format!(": {r}")).unwrap_or_default());
            let why: String = why.chars().take(2000).collect();
            if problem.as_deref() == Some(why.as_str()) {
                return Ok(());
            }
            v.insert("refund_problem".into(), json!(why));
        }
        _ => return Ok(()),
    }
    k.set_values_tx(sys, tx, "LiveTicket", ticket, v).await
}

/// Moves one ticket by its payment as it reads now, under the ticket's row lock: a Pending ticket whose payment is taken
/// is Paid and gets its link, one whose payment ended is Lapsed, and a Paid ticket whose payment is no longer taken (a
/// capture reversed) is Reversed and its links stop working. Anything else is left as it is, so an event told twice, or
/// one that names a payment that is not the ticket's or says what is not so, changes nothing.
async fn follow(k: &Kernel, sys: &Ctx, tx: &mut Tx, ticket: Uuid) -> Result<()> {
    let row: Option<(String, Uuid, String, Option<String>)> =
        sqlx::query_as("select status, broadcast, buyer_email, intent from e_live_ticket where tenant_id = $1 and id = $2 for update")
            .bind(sys.tenant)
            .bind(ticket)
            .fetch_optional(&mut **tx)
            .await?;
    let Some((status, broadcast, buyer, intent)) = row else { return Ok(()) };
    let Some(intent) = intent.and_then(|i| i.parse::<Uuid>().ok()) else { return Ok(()) };
    let payment = doc_of(call(k, sys, tx, READ, json!({"id": intent}), None).await?);
    // The ticket's own payment, as it was asked for.
    let own = s(&payment, "source_entity") == Some("LiveTicket")
        && s(&payment, "purpose") == Some("ticket")
        && s(&payment, "source_id") == Some(ticket.to_string().as_str());
    if !own {
        return Ok(());
    }
    let taken = s(&payment, "status").unwrap_or_default();
    let late = payment.get("late").and_then(Value::as_bool).unwrap_or(false);
    let mut v = Doc::new();
    match (status.as_str(), taken) {
        ("Pending" | "Lapsed", "Captured") => {
            let doc = k.get_tx(sys, tx, "Broadcast", broadcast, false).await?;
            // Taken in time for a broadcast still to watch: a ticket. Otherwise (it ended or was cancelled, or the payment
            // came after its page closed, or the ticket had lapsed) the money is given back, once.
            if status == "Pending" && !late && matches!(s(&doc, "status"), Some("Scheduled" | "Live")) {
                let link = mint(k, sys, tx, &doc, ticket, &buyer).await?;
                v.insert("status".into(), json!("Paid"));
                v.insert("link".into(), json!(link));
                v.insert("paid_at".into(), json!(ts(crate::now())));
            } else {
                let refund = give_back(k, sys, tx, ticket, intent, &payment, &doc, &buyer).await?;
                v.insert("status".into(), json!("Being Returned"));
                v.insert("refund".into(), json!(refund.to_string()));
            }
        }
        ("Pending", "Voided" | "Expired" | "Failed") => {
            v.insert("status".into(), json!("Lapsed"));
        }
        ("Paid", now) if !now.is_empty() && now != "Captured" => {
            // The money came back: the ticket ends, and every link made for it stops working at once (the relay asks again within
            // half a minute).
            links::revoke_label(tx, sys.tenant, broadcast, &format!("Ticket {buyer}")).await?;
            v.insert("status".into(), json!("Reversed"));
        }
        _ => return Ok(()),
    }
    k.set_values_tx(sys, tx, "LiveTicket", ticket, v).await
}

/// Money taken for a ticket that gives no access is asked back from Payments in full, once (the key is the ticket), and the
/// buyer told. Where Live holds a grant to approve its refunds on the account the refund is approved here, else it waits in
/// Payments for a person. Either way the ticket reads `Being Returned` until Payments says the refund is gone
/// (`follow_refund`): the refund's id is kept on the ticket.
async fn give_back(k: &Kernel, sys: &Ctx, tx: &mut Tx, ticket: Uuid, intent: Uuid, payment: &Doc, broadcast: &Doc, buyer: &str) -> Result<Uuid> {
    let amount = payment.get("captured_amount").cloned().unwrap_or(Value::Null);
    let key = format!("ticket-late-refund:{ticket}");
    let note = format!("Ticket {ticket} for {}: paid when it gave no access", s(broadcast, "title").unwrap_or_default());
    let params = |approve: bool| json!({"id": intent, "params": {"amount": amount, "reason": "Other", "note": note, "approve": approve}});
    // Approved by Live where an administrator granted it that; else a person in Payments approves it. A refused call leaves nothing behind.
    let asked = doc_of(match call(k, sys, tx, REFUND, params(true), Some(key.clone())).await {
        Err(Error::Forbidden(_)) => call(k, sys, tx, REFUND, params(false), Some(key)).await?,
        other => other?,
    });
    let refund = s(&asked, "refund").and_then(|r| r.parse::<Uuid>().ok()).ok_or_else(|| Error::internal("Payments answered a refund without its id"))?;
    let outcome = if s(&asked, "status") == Some("Requested") { "is being returned: a person confirms it" } else { "is on its way back" };
    tell_returned(k, sys, tx, ticket, buyer, broadcast, amount, outcome).await?;
    Ok(refund)
}

/// The buyer is told where the money taken for a ticket that gave no access stands (`live.ticket_returned`).
async fn tell_returned(k: &Kernel, sys: &Ctx, tx: &mut Tx, ticket: Uuid, buyer: &str, broadcast: &Doc, amount: Value, outcome: &str) -> Result<()> {
    let m = Message {
        template: "live.ticket_returned".into(),
        entity: Some("LiveTicket".into()),
        record: Some(ticket),
        to: vec![Recipient::address(buyer)],
        values: json!({"title": s(broadcast, "title"), "amount": amount, "outcome": outcome}).as_object().cloned().unwrap_or_default(),
        ..Default::default()
    };
    messages::send(k, tx, sys, &m).await?;
    Ok(())
}

/// A priced broadcast admits by link: nobody else can hold a ticket (`session::viewer`).
pub struct PriceHook;

#[async_trait]
impl DocHook for PriceHook {
    async fn validate_change(&self, hc: &mut HookCtx<'_>, _old: Option<&Doc>, doc: &Doc) -> Result<()> {
        if price(doc).is_some() {
            let set = settings::load(hc.kernel, hc.ctx, hc.tx).await?;
            if set.audience(doc) < 2 {
                return Err(Error::field("lpay_price", "a ticketed broadcast admits by link: set its audience to Link or Public"));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_price_asks_a_ticket_only_when_it_is_above_nothing() {
        let doc = |v: Value| json!({ "lpay_price": v }).as_object().cloned().unwrap();
        assert_eq!(price(&doc(json!("5.00"))).as_deref(), Some("5.00"));
        assert_eq!(price(&doc(json!(5))).as_deref(), Some("5"));
        for none in [json!("0"), json!("0.00"), Value::Null, json!("")] {
            assert!(price(&doc(none)).is_none());
        }
        assert!(price(&Doc::new()).is_none(), "without the package there is no field");
    }

    #[test]
    fn a_buyer_gives_one_plain_address() {
        assert!(email_ok("buyer@example.test"));
        for bad in ["", "buyer", "@example.test", "buyer@example", "a b@example.test", "a@b@example.test", "a@example.test,b@example.test", "<a@example.test>"]
        {
            assert!(!email_ok(bad), "{bad}");
        }
    }

    #[test]
    fn the_connectors_are_the_packages_they_name() {
        let mut all = ferrum_domain::packages().expect("platform packages");
        all.extend(crate::packages().expect("app packages"));
        let uses = |name: &str| -> Vec<(String, String)> {
            all.iter().find(|p| p.name() == name).unwrap().manifest.uses.iter().map(|u| (u.capability.clone(), u.version.clone())).collect()
        };
        assert_eq!(
            uses(PACKAGE),
            [
                (CREATE.to_string(), "^0.1".to_string()),
                (READ.to_string(), "^0.1".to_string()),
                (REFUND.to_string(), "^0.1".to_string()),
                (ACCOUNT.to_string(), "^0.1".to_string())
            ]
        );
        assert_eq!(uses(crate::members::PACKAGE), [(crate::members::HOLDS.to_string(), "^0.3".to_string())]);
        assert!(crate::PAYMENTS_CONNECTOR_MANIFEST.contains("packages: [live_payments]"));
        assert!(crate::MEMBERS_CONNECTOR_MANIFEST.contains("packages: [live_members]"));
    }
}
