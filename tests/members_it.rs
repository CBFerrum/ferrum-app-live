//! Live for Members end to end (LIVE-2) against a real PostgreSQL (`FERRUM_LIVE_TEST_DATABASE_URL`, the database is reset
//! first), with Finance stood in for by a test package that declares `SubscriptionAccess` and its query `holds`, answering
//! from a list the test keeps (the real one is ERP's, S3-2), and the relay behind its interface replaced by the fake.
//!
//! Covered: a_paywalled_broadcast_admits_holders_only, staff_watch_without_the_access, links_are_refused_on_a_paywall,
//! finance_unavailable_fails_closed.

use async_trait::async_trait;
use ferrum_app_live::relay::FakeRelay;
use ferrum_kernel::tenant::NewTenant;
use ferrum_kernel::{Ctx, Db, DbConfig, Doc, DocHook, Error, HookCtx, HookRegistry, Kernel, KernelSettings, Site, SiteRequest};
use ferrum_meta::Catalog;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use uuid::Uuid;

const PASSWORD: &str = "Correct-Horse-9";

/// The people (by address) whose subscription grants the access, and whether Finance is down.
static HOLDERS: Mutex<Vec<String>> = Mutex::new(Vec::new());
static DOWN: AtomicBool = AtomicBool::new(false);

fn obj(v: Value) -> Doc {
    v.as_object().cloned().unwrap()
}

fn uid(v: &Doc) -> Uuid {
    v["id"].as_str().unwrap().parse().unwrap()
}

/// Finance as far as Live uses it: `SubscriptionAccess` and the query `holds`, at the version Live was built for.
fn finance_stand_in() -> ferrum_meta::Package {
    let mut files = BTreeMap::new();
    files.insert(
        "package.yaml".to_string(),
        "package: finance\nversion: 0.3.0\nlabel: Finance stand-in\ndepends: [core]\nroles:\n  - name: Member\n    permissions:\n      - {entity: SubscriptionAccess, read: true}\n".to_string(),
    );
    files.insert(
        "entities/access.yaml".to_string(),
        r#"- name: SubscriptionAccess
  label: Subscription Access
  kind: master
  title_field: access_name
  fields:
    - {name: access_name, type: data, required: true}
  actions:
    - name: holds
      label: Holds
      permission: read
      read_only: true
      params:
        - {name: customer, type: data}
      contract:
        effect: query
        returns: {type: object, properties: {holds: {type: boolean}, seats: {type: integer}, subscriptions: {type: array, items: {type: string}}}}
        completion: "Whether the caller's subscription grants this access"
"#
        .to_string(),
    );
    ferrum_meta::catalog::load_package_files(&files).expect("finance stand-in")
}

struct StandIn;

#[async_trait]
impl DocHook for StandIn {
    async fn action(&self, hc: &mut HookCtx<'_>, name: &str, _doc: &Doc, _params: &Value) -> Result<Option<Value>, Error> {
        if name != "holds" {
            return Ok(None);
        }
        if DOWN.load(Ordering::SeqCst) {
            return Err(Error::Unavailable("finance is down".into()));
        }
        let holds = HOLDERS.lock().unwrap().iter().any(|e| *e == hc.ctx.email);
        Ok(Some(json!({"holds": holds, "seats": 1, "subscriptions": []})))
    }
}

struct T {
    k: Arc<Kernel>,
    tenant: Uuid,
}

impl T {
    /// One call to the app's endpoints as the server hands it over: `(status, json)`; a refusal that carries no words is 404.
    async fn post(&self, user: Option<&Ctx>, broadcast: Uuid, route: &str, body: Value) -> (u16, Value) {
        let req = SiteRequest {
            tenant: self.tenant,
            user: user.cloned(),
            method: "POST".into(),
            path: format!("/broadcasts/{broadcast}/{route}"),
            query: Map::new(),
            headers: Map::new(),
            body: body.to_string().into_bytes(),
            client_ip: "203.0.113.7".into(),
        };
        match self.k.hooks.site("live").expect("live site").handle(&self.k, req).await {
            Ok(r) => (r.status, serde_json::from_slice(&r.body).unwrap_or(Value::Null)),
            Err(Error::NotFound(_)) => (404, Value::Null),
            Err(e) => panic!("{e:?}"),
        }
    }

    async fn watch(&self, user: Option<&Ctx>, broadcast: Uuid, link: Option<&str>, n: u32) -> (u16, Value) {
        self.post(user, broadcast, "watch", json!({"link": link, "seat": format!("browser-{n:04}-abcdefghijkl")})).await
    }

    async fn person(&self, admin: &Ctx, email: &str, roles: &[&str]) -> Ctx {
        let roles: Vec<String> = roles.iter().map(|r| r.to_string()).collect();
        let id = self.k.create_user(admin, email, email, Some(PASSWORD), &roles, false).await.expect("user");
        self.k.load_ctx(self.tenant, id, None, "it".into()).await.expect("ctx")
    }
}

#[test]
fn live_members_end_to_end() {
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
    packages.push(finance_stand_in());
    packages.extend(ferrum_app_live::packages().expect("app packages").into_iter().filter(|p| p.name() != "live_payments"));
    let catalog = Catalog::from_packages(packages).expect("catalog");
    let mut hooks = HookRegistry::default();
    ferrum_domain::register(&mut hooks);
    hooks.app("finance", &[], |h| {
        h.register("SubscriptionAccess", Arc::new(StandIn));
    });
    hooks.own("finance", &["finance".to_string()]);
    let live: Vec<String> = ferrum_app_live::packages().unwrap().iter().map(|p| p.name().to_string()).collect();
    hooks.app("live", &[], |h| ferrum_app_live::register_with(h, Arc::new(FakeRelay::new())));
    hooks.own("live", &live);
    let settings = KernelSettings { ctx_ttl: std::time::Duration::ZERO, ..Default::default() };
    let k = Kernel::boot(db, catalog, hooks, settings, None).await.expect("boot");
    let tenant = k
        .create_tenant(NewTenant {
            slug: "club".into(),
            name: "Club".into(),
            admin_email: "admin@club.test".into(),
            admin_password: PASSWORD.into(),
            admin_name: None,
            packages: vec!["live".into(), "finance".into(), "live_members".into()],
            settings: Some(json!({"timezone": "UTC"})),
        })
        .await
        .expect("tenant");
    let t = T { k: k.clone(), tenant };
    let session = k.login("club", "admin@club.test", PASSWORD).await.expect("login");
    let admin = k.load_ctx(tenant, session.user, Some(session.token_version), "it".into()).await.expect("ctx");
    let set = uid(&k.insert(&admin, "LiveSettings", obj(json!({"relay_url": "https://relay.example.com"}))).await.unwrap());
    k.run_action(&admin, "LiveSettings", set, "set_signing_key", json!({"key": "key-1"})).await.unwrap();

    let gold = uid(&k.insert(&admin, "SubscriptionAccess", obj(json!({"access_name": "Gold"}))).await.unwrap());
    let manager = t.person(&admin, "manager@club.test", &["Live Manager"]).await;
    let holder = t.person(&admin, "holder@club.test", &["Member"]).await;
    let other = t.person(&admin, "other@club.test", &["Member"]).await;
    *HOLDERS.lock().unwrap() = vec!["holder@club.test".into()];
    let members =
        uid(&k.insert(&manager, "Broadcast", obj(json!({"title": "Members' night", "audience": "Public", "lmem_access": gold.to_string()}))).await.unwrap());

    // ───────────── a_paywalled_broadcast_admits_holders_only ─────────────
    assert_eq!(t.watch(Some(&holder), members, None, 1).await.0, 200, "the holder watches");
    let (st, refusal) = t.watch(Some(&other), members, None, 2).await;
    assert_eq!((st, refusal["members"].clone()), (404, json!(true)), "{refusal}");
    assert!(refusal["message"].as_str().is_some_and(|m| m.contains("for members")), "{refusal}");

    // ───────────── staff_watch_without_the_access ─────────────
    assert_eq!(t.watch(Some(&manager), members, None, 3).await.0, 200, "a member of the workspace with the right watches: they hold no subscription");
    assert!(!HOLDERS.lock().unwrap().iter().any(|e| e == "manager@club.test"));

    // ───────────── links_are_refused_on_a_paywall ─────────────
    let made = k.run_action(&manager, "Broadcast", members, "issue_viewer_link", json!({"label": "a guest"})).await.unwrap();
    let secret = made["secret"].as_str().unwrap().to_string();
    assert_eq!(t.watch(None, members, Some(&secret), 4).await.0, 404, "a valid viewing link is refused on a members' broadcast");
    assert_eq!(t.watch(None, members, None, 5).await.0, 404, "and so is the open door, though its audience is Public");

    // ───────────── finance_unavailable_fails_closed ─────────────
    DOWN.store(true, Ordering::SeqCst);
    assert_eq!(t.watch(Some(&holder), members, None, 6).await.0, 404, "Finance cannot answer: the holder is refused too");
    assert_eq!(t.watch(Some(&other), members, None, 7).await.0, 404);
    DOWN.store(false, Ordering::SeqCst);
    assert_eq!(t.watch(Some(&holder), members, None, 8).await.0, 200, "and admitted again when it can");
}
