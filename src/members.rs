//! A broadcast for members (the `live_members` package, with ERP's Finance): only signed-in people whose subscription
//! grants the broadcast's access watch it, and the workspace's own people by right. The question is asked of Finance
//! through the platform's gate as the watching person (`finance.subscription_access.holds`, a query, which runs as them:
//! Finance answers only about their own customers), at every renewal and every revalidation of the relay's. Anything
//! but a clear yes is a no: nobody gets in unasked.

use crate::payments;
use async_trait::async_trait;
use ferrum_kernel::capability::Invocation;
use ferrum_kernel::{Ctx, Doc, DocHook, Error, HookCtx, Kernel, Result, Tx};
use serde_json::json;
use uuid::Uuid;

pub(crate) const PACKAGE: &str = "live_members";
/// Finance's question, declared in the package's `uses`.
pub(crate) const HOLDS: &str = "finance.subscription_access.holds";

/// What a refused watcher of a members' broadcast is told.
pub(crate) const REFUSAL: &str = "This broadcast is for members. Sign in with the account that holds the membership.";

/// The access a broadcast is for members of; none for an ordinary broadcast (and where the package is not installed: the field is its own).
pub(crate) fn access(doc: &Doc) -> Option<Uuid> {
    crate::id(doc, "lmem_access")
}

/// Whether `ctx`'s person holds `access` now, asked of Finance in `tx`. Any error (Finance not installed, not found, down)
/// is no: the broadcast and the error's code go to the log, nothing else.
pub(crate) async fn holds(k: &Kernel, ctx: &Ctx, tx: &mut Tx, access: Uuid, broadcast: Uuid) -> bool {
    let ask = Invocation::new(HOLDS, json!({"id": access, "params": {}}));
    let answer = match crate::keys::handle() {
        Ok(handle) => k.call_tx(&handle, ctx, tx, &ask).await,
        Err(e) => Err(e),
    };
    match answer {
        Ok(r) => r.result["holds"].as_bool() == Some(true),
        Err(e) => {
            tracing::warn!(%broadcast, code = e.code(), "a membership could not be checked: the broadcast is closed to this viewer");
            false
        }
    }
}

/// A broadcast is for members or ticketed, not both.
pub struct AccessHook;

#[async_trait]
impl DocHook for AccessHook {
    async fn validate_change(&self, _hc: &mut HookCtx<'_>, _old: Option<&Doc>, doc: &Doc) -> Result<()> {
        if access(doc).is_some() && payments::price(doc).is_some() {
            return Err(Error::field("lmem_access", "a broadcast is for members or ticketed, not both"));
        }
        Ok(())
    }
}
