//! Live Tickets end to end (LIVE-1) against a real PostgreSQL (`FERRUM_LIVE_TEST_DATABASE_URL`, the database is reset
//! first), with Payments the real app answering through the platform's gate and a manual payment account (a bank
//! transfer a Payments Manager marks received), and the relay behind its interface replaced by the fake.
//!
//! Covered: a_ticket_bought_mints_one_viewing_link, the_paywall_refuses_without_a_paid_ticket,
//! asking_twice_for_one_address_makes_one_ticket, an_expired_payment_lapses_the_ticket, a_priced_broadcast_must_admit_by_link.

use chrono::Utc;
use ferrum_app_live::relay::FakeRelay;
use ferrum_kernel::tenant::NewTenant;
use ferrum_kernel::{Ctx, Db, DbConfig, Doc, Error, EventSink, HookRegistry, Kernel, KernelSettings, ListQuery, SiteRequest};
use ferrum_meta::Catalog;
use serde_json::{Map, Value, json};
use std::sync::{Arc, Mutex};
use uuid::Uuid;

const PASSWORD: &str = "Correct-Horse-9";

fn obj(v: Value) -> Doc {
    v.as_object().cloned().unwrap()
}

fn uid(v: &Doc) -> Uuid {
    v["id"].as_str().unwrap().parse().unwrap()
}

fn num(v: &Value) -> f64 {
    v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string()).parse().unwrap_or_else(|_| panic!("a number: {v}"))
}

#[track_caller]
fn refused<T: std::fmt::Debug>(r: Result<T, Error>, kind: &str) -> String {
    let ok = matches!((&r, kind), (Err(Error::Invalid(_) | Error::Validation(_)), "invalid") | (Err(Error::NotFound(_)), "not found"));
    assert!(ok, "expected {kind}, got {r:?}");
    match r {
        Err(Error::Validation(v)) => v.iter().map(|f| format!("{}: {}", f.field, f.message)).collect::<Vec<_>>().join("; "),
        Err(e) => e.to_string(),
        Ok(_) => unreachable!(),
    }
}

/// What the server's own mailer was asked to send: (to, subject, html).
#[derive(Default)]
struct Sent(Mutex<Vec<(String, String, String)>>);

#[async_trait::async_trait]
impl ferrum_kernel::Mailer for Sent {
    async fn send(&self, to: &str, subject: &str, html: &str) -> Result<(), Error> {
        self.0.lock().unwrap().push((to.into(), subject.into(), html.into()));
        Ok(())
    }
}

struct T {
    k: Arc<Kernel>,
    tenant: Uuid,
    admin: Ctx,
    mail: Arc<Sent>,
}

impl T {
    async fn site(&self, user: Option<&Ctx>, method: &str, path: &str, body: Value) -> (u16, Value) {
        let req = SiteRequest {
            tenant: self.tenant,
            user: user.cloned(),
            method: method.into(),
            path: path.into(),
            query: Map::new(),
            headers: Map::new(),
            body: if body.is_null() { vec![] } else { body.to_string().into_bytes() },
            client_ip: "203.0.113.7".into(),
        };
        match self.k.hooks.site("live").expect("live site").handle(&self.k, req).await {
            Ok(r) => (r.status, serde_json::from_slice(&r.body).unwrap_or(Value::Null)),
            Err(Error::NotFound(_)) => (404, Value::Null),
            Err(Error::Validation(_) | Error::Invalid(_)) => (422, Value::Null),
            Err(e) => panic!("{e:?}"),
        }
    }

    async fn ticket(&self, broadcast: Uuid, email: &str) -> (u16, Value) {
        self.site(None, "POST", &format!("/broadcasts/{broadcast}/ticket"), json!({"email": email})).await
    }

    async fn watch(&self, user: Option<&Ctx>, broadcast: Uuid, link: Option<&str>, n: u32) -> (u16, Value) {
        self.site(user, "POST", &format!("/broadcasts/{broadcast}/watch"), json!({"link": link, "seat": format!("browser-{n:04}-abcdefghijkl")})).await
    }

    async fn count(&self, sql: &str, id: Uuid) -> i64 {
        let mut tx = self.k.db.tenant_tx(self.tenant).await.unwrap();
        let n = sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_string()))
            .bind(self.tenant)
            .bind(id)
            .fetch_one(&mut *tx)
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
        tx.commit().await.unwrap();
        n
    }

    /// A write in the tenant's database with the tenant as $1 and `id` as $2 (to set a payment as the provider would leave it).
    async fn exec(&self, sql: &str, id: Uuid) {
        let mut tx = self.k.db.tenant_tx(self.tenant).await.unwrap();
        let n = sqlx::query(sqlx::AssertSqlSafe(sql.to_string()))
            .bind(self.tenant)
            .bind(id)
            .execute(&mut *tx)
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"))
            .rows_affected();
        assert_eq!(n, 1, "{sql} changed one row");
        tx.commit().await.unwrap();
    }

    async fn find_one(&self, entity: &str, filters: Value) -> Doc {
        let q = ListQuery { filters: ferrum_kernel::query::parse_filters(&filters).unwrap(), limit: Some(500), ..Default::default() };
        let rows = self.k.list(&self.admin, entity, &q).await.unwrap().rows;
        assert_eq!(rows.len(), 1, "{entity} {filters}");
        rows[0].clone()
    }

    /// Events and jobs, until nothing is left that is due: the payment's events reach Live, its mail goes out.
    async fn settle(&self) {
        for _ in 0..4 {
            self.k.dispatch_outbox_once().await.expect("events");
            for _ in 0..20 {
                let mut tx = self.k.db.system_tx().await.expect("tx");
                sqlx::query("update job set run_at = now() where id in (select id from job where status = 'queued' and run_at > now() for update skip locked)")
                    .execute(&mut *tx)
                    .await
                    .expect("jobs due");
                tx.commit().await.expect("commit");
                if self.k.run_jobs_once(4).await.unwrap_or(0) == 0 {
                    break;
                }
            }
        }
    }

    /// Delivers Payments' event `topic` about `ticket` to every sink again, as the outbox would on a second delivery.
    async fn deliver(&self, topic: &str, ticket: Uuid) {
        let ev = ferrum_kernel::outbox::Event {
            id: 1_000_000,
            tenant_id: self.tenant,
            topic: topic.into(),
            payload: json!({"source_entity": "LiveTicket", "source_id": ticket.to_string(), "purpose": "ticket", "status": "Captured"}),
            schema_version: 1,
            ..Default::default()
        };
        for (_, sink) in self.k.hooks.event_sinks(&self.admin.schema.packages) {
            sink.on_event(&self.k, &ev).await.expect("event");
        }
    }
}

async fn at_screen(k: &Kernel, ctx: &Ctx) -> Ctx {
    use ferrum_kernel::zones::{Credential, Entry, Placed, Zones};
    let entry = Arc::new(Entry { zones: Arc::new(Zones::default()), placed: Placed::Nowhere, address: "10.1.2.3".into(), credential: Credential::Cookie });
    let c = k.request_ctx_as(ctx.tenant, ctx.user, None, ctx.request_id.clone(), &entry, true).await.expect("at a screen");
    // People who decide on money do it at a screen, having just shown it is them.
    Ctx { proof: ferrum_kernel::controls::Proof::Person { at: Some(Utc::now()), staff: true }, ..c }
}

#[test]
fn live_tickets_end_to_end() {
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(scenario()).await.unwrap() });
}

async fn scenario() {
    let url = std::env::var("FERRUM_LIVE_TEST_DATABASE_URL").unwrap_or_else(|_| "postgres://ferrum:ferrum@localhost:5432/ferrum_live_test".into());
    let db = Db::connect(DbConfig { url: url.clone(), max_connections: 24, ..Default::default() }).await.expect("connect");
    sqlx::raw_sql("drop schema if exists vault cascade; drop schema if exists public cascade; create schema public;").execute(&db.pool).await.expect("reset");
    let opener = ferrum_kernel::vault::Opener {
        database_url: url,
        file: "/nonexistent/root.key".into(),
        kdf: ferrum_kernel::vault::Kdf { m_kib: 64, t: 1, p: 1 },
        ..Default::default()
    };
    ferrum_kernel::vault::open(&db, opener, false).await.expect("the vault");
    let mut packages = ferrum_domain::packages().expect("platform packages");
    packages.extend(ferrum_app_erp::packages().expect("ERP's packages"));
    packages.extend(ferrum_app_payments::packages().expect("Payments' packages"));
    packages.extend(ferrum_app_live::packages().expect("app packages"));
    let catalog = Catalog::from_packages(packages).expect("catalog");
    let mut hooks = HookRegistry::default();
    ferrum_domain::register(&mut hooks);
    let erp: Vec<String> = ferrum_app_erp::packages().unwrap().iter().map(|p| p.name().to_string()).collect();
    hooks.app("erp", &[], ferrum_app_erp::register);
    hooks.own("erp", &erp);
    let payments: Vec<String> = ferrum_app_payments::packages().unwrap().iter().map(|p| p.name().to_string()).collect();
    hooks.app("payments", &[], ferrum_app_payments::register);
    hooks.own("payments", &payments);
    let live: Vec<String> = ferrum_app_live::packages().unwrap().iter().map(|p| p.name().to_string()).collect();
    hooks.app("live", &[], |h| ferrum_app_live::register_with(h, Arc::new(FakeRelay::new())));
    hooks.own("live", &live);
    let mail = Arc::new(Sent::default());
    // The payer's page is at the server's public address, and a link in a mail is built from it.
    let settings = KernelSettings { public_url: Some("https://ferrum.example.test".into()), ctx_ttl: std::time::Duration::ZERO, ..Default::default() };
    let k = Kernel::boot(db, catalog, hooks, settings, Some(mail.clone())).await.expect("boot");
    ferrum_domain::maintenance(&k).await.expect("partitions");
    let tenant = k
        .create_tenant(NewTenant {
            slug: "gala".into(),
            name: "Gala".into(),
            admin_email: "admin@gala.test".into(),
            admin_password: PASSWORD.into(),
            admin_name: None,
            packages: vec!["live".into(), "payments".into(), "live_payments".into()],
            settings: Some(json!({"timezone": "UTC"})),
        })
        .await
        .expect("tenant");
    let session = k.login("gala", "admin@gala.test", PASSWORD).await.expect("login");
    let admin = k.load_ctx(tenant, session.user, Some(session.token_version), "it".into()).await.expect("ctx");
    let t = T { k: k.clone(), tenant, admin: admin.clone(), mail: mail.clone() };

    // A payment account that is a bank transfer: a Payments Manager marks the money received.
    let a = at_screen(&k, &admin).await;
    let inr = t.find_one("Currency", json!({"code": "INR"})).await;
    let company = uid(&k.insert(&a, "Company", obj(json!({"company_name": "Gala Ltd", "abbr": "GL", "default_currency": inr["id"]}))).await.unwrap());
    let bank = t.find_one("Account", json!({"account_name": "Primary Bank", "company": company.to_string()})).await;
    let account = uid(&k
        .insert(
            &a,
            "PaymentAccount",
            obj(json!({"account_name": "Bank transfer", "company": company.to_string(), "currency": inr["id"], "capture": "Automatic",
                       "clearing_account": bank["id"], "instructions": "Pay to account 12345"})),
        )
        .await
        .unwrap());
    t.settle().await;
    let cashier_user = k.create_user(&admin, "cashier@gala.test", "Cashier", Some(PASSWORD), &["Payments Manager".to_string()], false).await.expect("user");
    let cashier = at_screen(&k, &k.load_ctx(tenant, cashier_user, None, "it".into()).await.unwrap()).await;

    // Live Settings: a relay and its key, and the account tickets are paid through.
    let set = uid(&k
        .insert(&admin, "LiveSettings", obj(json!({"relay_url": "https://relay.example.com", "lpay_payment_account": account.to_string()})))
        .await
        .unwrap());
    k.run_action(&admin, "LiveSettings", set, "set_signing_key", json!({"key": "key-1"})).await.unwrap();
    let broadcast = |extra: Value| {
        let k = &k;
        let admin = &admin;
        async move {
            let mut v = obj(json!({"title": "Gala night", "audience": "Public", "planned_start": "2031-01-01T18:00:00Z"}));
            v.extend(obj(extra));
            uid(&k.insert(admin, "Broadcast", v).await.unwrap_or_else(|e| panic!("broadcast: {e:?}")))
        }
    };

    // ───────────── a_ticket_bought_mints_one_viewing_link ─────────────
    let gala = broadcast(json!({"lpay_price": "5.00"})).await;
    let (status, bought) = t.ticket(gala, "Buyer@Example.Test").await;
    assert_eq!(status, 200, "{bought}");
    assert!(bought["pay_url"].as_str().is_some_and(|u| u.starts_with("http")), "{bought}");
    assert_eq!(bought.as_object().unwrap().len(), 1, "nothing of a link is answered: {bought}");
    let tickets = "select count(*) from e_live_ticket where tenant_id = $1 and broadcast = $2";
    assert_eq!(t.count(tickets, gala).await, 1);
    let ticket_row = t.find_one("LiveTicket", json!({"broadcast": gala.to_string()})).await;
    let ticket = uid(&ticket_row);
    assert_eq!(
        (ticket_row["status"].as_str(), ticket_row["buyer_email"].as_str(), ticket_row["link"].clone()),
        (Some("Pending"), Some("buyer@example.test"), Value::Null)
    );
    let intent = k.get(&admin, "PaymentIntent", ticket_row["intent"].as_str().unwrap().parse().unwrap(), false).await.unwrap();
    assert_eq!(
        (intent["purpose"].as_str(), intent["source_entity"].as_str(), intent["source_id"].as_str(), num(&intent["amount"])),
        (Some("ticket"), Some("LiveTicket"), Some(ticket.to_string().as_str()), 5.0)
    );
    assert_eq!(t.count("select count(*) from e_payment_intent where tenant_id = $1 and source_id = $2::text", ticket).await, 1);
    // Payments' development engine: the bank transfer is marked received, and its event reaches Live.
    let intent_id = uid(&intent);
    k.run_action(&cashier, "PaymentIntent", intent_id, "mark_received", json!({"amount": "5.00", "reference": "TRF-1"})).await.unwrap();
    t.settle().await;
    let paid = k.get(&admin, "LiveTicket", ticket, false).await.unwrap();
    assert_eq!(paid["status"], "Paid", "{paid:?}");
    assert!(paid["link"].as_str().is_some() && paid["paid_at"].as_str().is_some());
    let viewer_links = "select count(*) from e_broadcast_link where tenant_id = $1 and broadcast = $2 and kind = 'Viewer'";
    assert_eq!(t.count(viewer_links, gala).await, 1);
    let mails = |t: &T| t.mail.0.lock().unwrap().iter().filter(|m| m.0 == "buyer@example.test" && m.1.starts_with("Your ticket")).cloned().collect::<Vec<_>>();
    let sent = mails(&t);
    assert_eq!(sent.len(), 1, "{sent:?}");
    let marker = format!("/api/site/gala/live/watch/{gala}#k=");
    let at = sent[0].2.find(&marker).unwrap_or_else(|| panic!("the mail carries the link: {}", sent[0].2)) + marker.len();
    let secret: String = sent[0].2[at..].chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_').collect();
    // The same event again: still one link, one message (the status <> 'Pending' return of the sink is this test's guard).
    t.deliver("payments.intent_captured", ticket).await;
    t.settle().await;
    assert_eq!(t.count(viewer_links, gala).await, 1, "the event again mints nothing");
    assert_eq!(mails(&t).len(), 1, "and sends nothing");
    assert_eq!(t.watch(None, gala, Some(&secret), 1).await.0, 200, "the ticket's link is admitted");

    // ───────────── the_paywall_refuses_without_a_paid_ticket ─────────────
    let (st, refusal) = t.watch(None, gala, None, 2).await;
    assert_eq!(st, 404, "an anonymous watcher with no link is refused: {refusal}");
    assert_eq!(num(&refusal["ticket"]["price"]), 5.0, "and told the price: {refusal}");
    let (_, pending) = t.ticket(gala, "later@example.test").await;
    assert!(pending["pay_url"].is_string());
    assert_eq!(t.watch(None, gala, None, 3).await.0, 404, "a Pending ticket's buyer has no link: refused");
    assert_eq!(t.watch(Some(&admin), gala, None, 4).await.0, 200, "a member of the workspace with the right watches without a ticket");
    k.update(&admin, "Broadcast", gala, obj(json!({"lpay_price": null})), None).await.unwrap();
    assert_eq!(t.watch(None, gala, None, 5).await.0, 200, "with the price emptied the open door admits again");
    k.update(&admin, "Broadcast", gala, obj(json!({"lpay_price": "5.00"})), None).await.unwrap();

    // ───────────── asking_twice_for_one_address_makes_one_ticket ─────────────
    let twice = broadcast(json!({"lpay_price": "5.00"})).await;
    let (_, first) = t.ticket(twice, "twice@example.test").await;
    let (_, second) = t.ticket(twice, "Twice@Example.test").await;
    assert_eq!(first["pay_url"], second["pay_url"], "the same payment page");
    assert_eq!(t.count(tickets, twice).await, 1);
    let twice_ticket = uid(&t.find_one("LiveTicket", json!({"broadcast": twice.to_string()})).await);
    assert_eq!(
        t.count("select count(*) from e_payment_intent where tenant_id = $1 and source_id = $2::text", twice_ticket).await,
        1,
        "one intent: its key is the ticket's"
    );
    refused(k.insert(&admin, "Broadcast", obj(json!({"title": "x", "audience": "Members", "lpay_price": "5"}))).await, "invalid");

    // ───────────── an_expired_payment_lapses_the_ticket ─────────────
    // The event is a hint: the payment is read, so it must really have ended.
    t.deliver("payments.intent_expired", twice_ticket).await;
    assert_eq!(k.get(&admin, "LiveTicket", twice_ticket, false).await.unwrap()["status"], "Pending", "an expiry the payment does not show changes nothing");
    let twice_intent: Uuid = k.get(&admin, "LiveTicket", twice_ticket, false).await.unwrap()["intent"].as_str().unwrap().parse().unwrap();
    t.exec("update e_payment_intent set status = 'Expired' where tenant_id = $1 and id = $2", twice_intent).await;
    t.deliver("payments.intent_expired", twice_ticket).await;
    let lapsed = k.get(&admin, "LiveTicket", twice_ticket, false).await.unwrap();
    assert_eq!((lapsed["status"].as_str(), lapsed["link"].clone()), (Some("Lapsed"), Value::Null));
    assert_eq!(t.count("select count(*) from e_broadcast_link where tenant_id = $1 and broadcast = $2", twice).await, 0, "no link");
    t.deliver("payments.intent_captured", twice_ticket).await;
    assert_eq!(k.get(&admin, "LiveTicket", twice_ticket, false).await.unwrap()["status"], "Lapsed", "a late event moves a Lapsed ticket no more");

    // ───────────── a_reversed_capture_ends_access: the event is a hint, the payment is read ─────────────
    // An event naming a ticket whose payment is still open, or a ticket that is not there, changes nothing.
    let later = uid(&t.find_one("LiveTicket", json!({"buyer_email": "later@example.test"})).await);
    let links_of = "select count(*) from e_broadcast_link where tenant_id = $1 and broadcast = $2";
    let before = t.count(links_of, gala).await;
    t.deliver("payments.intent_captured", later).await;
    t.deliver("payments.intent_captured", Uuid::now_v7()).await;
    t.deliver("payments.intent_capture_reversed", later).await;
    assert_eq!((k.get(&admin, "LiveTicket", later, false).await.unwrap()["status"].clone(), t.count(links_of, gala).await), (json!("Pending"), before));
    assert_eq!(k.get(&admin, "LiveTicket", ticket, false).await.unwrap()["status"], "Paid", "an event of another payment does not move this ticket");
    // The paid ticket's capture is reversed: the ticket ends and its link stops working, once.
    t.exec("update e_payment_intent set status = 'Processing' where tenant_id = $1 and id = $2", intent_id).await;
    t.deliver("payments.intent_capture_reversed", ticket).await;
    t.deliver("payments.intent_capture_reversed", ticket).await;
    assert_eq!(k.get(&admin, "LiveTicket", ticket, false).await.unwrap()["status"], "Reversed");
    assert_eq!(t.count("select count(*) from e_broadcast_link where tenant_id = $1 and broadcast = $2 and revoked_at is not null", gala).await, 1);
    assert_eq!(t.watch(None, gala, Some(&secret), 9).await.0, 404, "the reversed ticket's link no longer admits");

    // ───────────── money_taken_after_the_broadcast_ended_is_given_back_once: without the grant, then with it ─────────────
    let refunds = "select count(*) from e_payment_refund where tenant_id = $1 and intent = $2";
    let late_one = async |email: &str| -> (Uuid, Uuid, Uuid) {
        let b = broadcast(json!({"lpay_price": "5.00"})).await;
        assert_eq!(t.ticket(b, email).await.0, 200);
        let tk = uid(&t.find_one("LiveTicket", json!({"broadcast": b.to_string()})).await);
        // The broadcast is called off while the payer is still at the payment page; then the money arrives.
        k.run_action(&admin, "Broadcast", b, "call_off", Value::Null).await.unwrap();
        let pi: Uuid = k.get(&admin, "LiveTicket", tk, false).await.unwrap()["intent"].as_str().unwrap().parse().unwrap();
        k.run_action(&cashier, "PaymentIntent", pi, "mark_received", json!({"amount": "5.00", "reference": format!("TRF-{tk}")})).await.unwrap();
        t.settle().await;
        (b, tk, pi)
    };
    let returned = |t: &T, email: &str| t.mail.0.lock().unwrap().iter().filter(|m| m.0 == email && m.1.starts_with("Your payment for")).count();
    let (b1, tk1, pi1) = late_one("late1@example.test").await;
    let one = k.get(&admin, "LiveTicket", tk1, false).await.unwrap();
    assert_eq!((one["status"].as_str(), one["link"].clone()), (Some("Being Returned"), Value::Null), "no grant: a person in Payments approves the refund");
    assert_eq!(t.count(refunds, pi1).await, 1);
    assert_eq!(t.count("select count(*) from e_broadcast_link where tenant_id = $1 and broadcast = $2", b1).await, 0, "no link for money that gives no access");
    t.deliver("payments.intent_captured", tk1).await;
    t.settle().await;
    assert_eq!((t.count(refunds, pi1).await, returned(&t, "late1@example.test")), (1, 1), "told twice, asked and told once");
    // ───────────── being_returned_moves_on: the refund is read back, never taken from the event ─────────────
    let refund1: Uuid = one["refund"].as_str().expect("the ticket keeps its refund").parse().unwrap();
    t.deliver("payments.refund_succeeded", tk1).await;
    t.deliver("payments.refund_succeeded", later).await;
    assert_eq!(
        k.get(&admin, "LiveTicket", tk1, false).await.unwrap()["status"],
        "Being Returned",
        "the refund is still only asked: an event that says otherwise changes nothing"
    );
    assert_eq!(k.get(&admin, "LiveTicket", later, false).await.unwrap()["status"], "Pending", "an event of another refund changes nothing");
    // A failed refund keeps the ticket as it is and says why.
    t.exec("update e_payment_refund set status = 'Failed', last_refusal = 'the bank refused it' where tenant_id = $1 and id = $2", refund1).await;
    t.deliver("payments.refund_failed", tk1).await;
    let failed = k.get(&admin, "LiveTicket", tk1, false).await.unwrap();
    assert_eq!(failed["status"], "Being Returned");
    assert!(failed["refund_problem"].as_str().is_some_and(|p| p.contains("the bank refused it")), "{failed:?}");
    // ...and a person approves it in Payments later: the ticket reads Refunded, the buyer is told once more.
    t.exec("update e_payment_refund set status = 'Requested', last_refusal = null where tenant_id = $1 and id = $2", refund1).await;
    // (A bank-transfer account sends nothing: the person approves it and records it paid out.)
    let pay_out = async |rf: Uuid| {
        if k.get(&cashier, "PaymentRefund", rf, false).await.unwrap()["status"] == "Requested" {
            k.submit(&cashier, "PaymentRefund", rf, None).await.expect("approved by another person");
        }
        k.run_action(&cashier, "PaymentRefund", rf, "mark_paid_out", json!({"reference": format!("TRF-BACK-{rf}")})).await.expect("recorded paid out");
    };
    pay_out(refund1).await;
    t.settle().await;
    assert_eq!(k.get(&admin, "LiveTicket", tk1, false).await.unwrap()["status"], "Refunded");
    assert_eq!(returned(&t, "late1@example.test"), 2);
    t.deliver("payments.refund_succeeded", tk1).await;
    t.settle().await;
    assert_eq!(returned(&t, "late1@example.test"), 2, "once");
    let grant = json!({"app": "live", "may": "Approve Its Refunds", "account": account.to_string(), "up_to": "1000", "per_day": "5000"});
    k.insert(&a, "PaymentGrant", obj(grant)).await.unwrap();
    let (_, tk2, pi2) = late_one("late2@example.test").await;
    // A grant lets Live approve at once where the account allows it; a bank-transfer account still needs a person to record the payout.
    let refund2: Uuid = k.get(&admin, "LiveTicket", tk2, false).await.unwrap()["refund"].as_str().unwrap().parse().unwrap();
    assert_eq!(k.get(&admin, "LiveTicket", tk2, false).await.unwrap()["status"], "Being Returned");
    pay_out(refund2).await;
    t.settle().await;
    assert_eq!(
        k.get(&admin, "LiveTicket", tk2, false).await.unwrap()["status"],
        "Refunded",
        "within Live's grant the refund is approved at once, and when it is gone the ticket says so"
    );
    assert_eq!((t.count(refunds, pi2).await, returned(&t, "late2@example.test")), (1, 2));

    // ───────────── asking_for_tickets_is_bounded: a public route cannot start payments without end ─────────────
    let crowded = broadcast(json!({"lpay_price": "5.00"})).await;
    {
        let sys = Ctx::system(tenant, admin.schema.clone());
        let mut tx = k.db.tenant_tx(tenant).await.unwrap();
        for i in 0..50 {
            let v = obj(json!({"broadcast": crowded.to_string(), "buyer_email": format!("crowd{i}@example.test"), "amount": "5.00", "status": "Pending"}));
            k.insert_tx(&sys, &mut tx, "LiveTicket", v).await.unwrap();
        }
        tx.commit().await.unwrap();
    }
    let (st, said) = t.ticket(crowded, "onemore@example.test").await;
    assert_eq!(st, 429, "{said}");
    assert_eq!(t.count(tickets, crowded).await, 50, "no ticket and no payment were made for it");
    assert_eq!(t.ticket(gala, "after-crowd@example.test").await.0, 200, "another broadcast is not held");

    // ───────────── a_priced_broadcast_must_admit_by_link ─────────────
    let members = broadcast(json!({"audience": "Link"})).await;
    let said = refused(k.update(&admin, "Broadcast", members, obj(json!({"audience": "Members", "lpay_price": "5"})), None).await, "invalid");
    assert!(said.contains("lpay_price"), "{said}");
}
