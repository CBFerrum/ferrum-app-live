//! Live: one-to-many live video at low delay, through a Media over QUIC relay beside the stack.
//!
//! * `Broadcast` is one live video from a presenter to an audience. It may be about any record
//!   (`reference_entity`, `reference_id`) or stand alone. Its status (Scheduled, Live, Ended, Cancelled)
//!   is moved only by this app.
//! * The relay admits people with short-lived signed tokens for one broadcast's path. Everything the app
//!   knows of the relay is behind [`relay::Relay`] ([`relay::MoqRelay`], [`relay::FakeRelay`]).
//! * Routes (`site.rs`): start publishing, renew, end; watch, renew, leave; the watch page and the embed
//!   description. Presenters and viewers are told apart by `access.rs`; seats, the app's own count of who
//!   is watching, are `seats.rs`.
//! * Upkeep ends broadcasts nobody presents, forgets old seats and clears old replay links.

mod access;
mod broadcast;
mod health;
mod keys;
mod links;
mod members;
mod module;
mod page;
mod payments;
mod qa;
pub mod relay;
mod reports;
mod seats;
mod session;
mod settings;
mod site;
mod upkeep;

use chrono::{DateTime, SecondsFormat, TimeZone, Utc};
use ferrum_domain::reports::ReportSource;
use ferrum_kernel::{Doc, HookRegistry, Kernel, Result};
use serde_json::Value;
use std::sync::Arc;
use uuid::Uuid;

include!(concat!(env!("OUT_DIR"), "/packages.rs"));
include!(concat!(env!("OUT_DIR"), "/ui.rs"));

/// This app's manifest (`app.yaml`).
pub const MANIFEST: &str = include_str!("../app.yaml");

pub(crate) const PACKAGE: &str = "live";

/// This app's metadata packages, embedded at build time.
pub fn packages() -> std::result::Result<Vec<ferrum_meta::Package>, ferrum_meta::MetaError> {
    ferrum_meta::catalog::load_embedded(EMBEDDED)
}

/// Registers this app's hooks, its endpoints and its health check, for `moq-relay`.
pub fn register(hooks: &mut HookRegistry) {
    register_with(hooks, Arc::new(relay::MoqRelay));
}

/// [`register`] with another relay behind the interface (a test's). Call either inside the platform's registration
/// of the app, `hooks.app("live", …)`: Live takes its own vault handle there (its keys, `keys.rs`).
pub fn register_with(hooks: &mut HookRegistry, relay: Arc<dyn relay::Relay>) {
    keys::remember(hooks.vault());
    hooks
        .register("LiveSettings", Arc::new(settings::SettingsHook { relay: relay.clone() }))
        .register("Broadcast", Arc::new(broadcast::BroadcastHook { relay: relay.clone() }))
        .register("BroadcastLink", Arc::new(links::LinkHook))
        .add_health(PACKAGE, Arc::new(health::RelayHealth { relay: relay.clone() }))
        .add_site(PACKAGE, Arc::new(site::LiveSite { relay }))
        // Payments' events about tickets (the sink itself looks only where Live Tickets is installed).
        .add_event_sink(Arc::new(payments::TicketEvents));
    // The connector with Payments: only where Live Tickets is installed.
    hooks.scoped(&[payments::PACKAGE.to_string()], |h| {
        h.register("Broadcast", Arc::new(payments::PriceHook));
    });
    // The connector with Finance: only where Live for Members is installed.
    hooks.scoped(&[members::PACKAGE.to_string()], |h| {
        h.register("Broadcast", Arc::new(members::AccessHook));
    });
}

/// The manifest of the connector app with Payments (`connectors/payments/app.yaml`): its package is `live_payments`, its
/// code this crate's. It ships with Live.
pub const PAYMENTS_CONNECTOR_MANIFEST: &str = include_str!("../connectors/payments/app.yaml");

/// The manifest of the connector app with Finance (`connectors/members/app.yaml`): its package is `live_members`, its code
/// this crate's. It ships with Live.
pub const MEMBERS_CONNECTOR_MANIFEST: &str = include_str!("../connectors/members/app.yaml");

/// This app's reports.
pub fn reports() -> Vec<Arc<dyn ReportSource>> {
    vec![Arc::new(reports::LiveReports)]
}

/// One workspace's upkeep, which the platform runs about once a minute where Live is installed, on whichever replica is
/// free, and may run again: ends broadcasts nobody presents, forgets seats and clears replay links past their retention.
pub async fn maintenance(k: &Kernel, tenant: Uuid) -> Result<()> {
    upkeep::run(k, tenant).await
}

// ───────────────────────────── shared helpers ─────────────────────────────

pub(crate) use ferrum_domain::util::{elevated, id, rows, s};

pub(crate) fn int(doc: &Doc, key: &str) -> i64 {
    doc.get(key).and_then(Value::as_i64).unwrap_or(0)
}

pub(crate) fn doc_id(doc: &Doc) -> Result<Uuid> {
    id(doc, "id").ok_or_else(|| ferrum_kernel::Error::internal("record without id"))
}

/// RFC 3339 UTC with milliseconds, the kernel's canonical date-time form.
pub(crate) fn ts(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// Now, to the millisecond: the precision timestamps are stored with.
pub(crate) fn now() -> DateTime<Utc> {
    let n = Utc::now();
    Utc.timestamp_millis_opt(n.timestamp_millis()).single().unwrap_or(n)
}

pub(crate) fn time(doc: &Doc, key: &str) -> Option<DateTime<Utc>> {
    s(doc, key).and_then(|v| ferrum_kernel::value::parse_datetime(v).ok())
}

/// A broadcast's path on the relay: the workspace's prefix, the workspace and the broadcast (UUIDs without
/// hyphens), so workspaces sharing a relay stay apart and nothing a person typed is in it.
pub(crate) fn path_of(prefix: &str, tenant: Uuid, broadcast: Uuid) -> String {
    format!("{prefix}/{}/{}", tenant.simple(), broadcast.simple())
}
