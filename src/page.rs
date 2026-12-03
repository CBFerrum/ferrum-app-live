//! The watch page and the presenter's page: one small document each, served by the app at
//! `/api/site/{workspace}/live/watch/{id}` and `…/present/{id}` (and under `/api/app/live/` for signed-in
//! people). The page holds no wording of its own: what it shows is what the server answers. It loads one
//! script, the player or the capture element, from the address Live Settings names, and talks to the relay
//! straight from the browser. A link's secret rides in the address's fragment, which a browser never sends on.

use ferrum_kernel::SiteResponse;

/// `scheme://host[:port]` of an address, for a content-security policy.
pub fn origin(url: &str) -> Option<String> {
    let (scheme, rest) = url.trim().split_once("://")?;
    let host = rest.split(['/', '?', '#']).next().filter(|h| !h.is_empty() && !h.contains('@'))?;
    matches!(scheme, "https" | "http").then(|| format!("{scheme}://{host}"))
}

/// Whether an address may be the script a page loads: it goes into the page as a string, so only a plain https address
/// (or localhost, to try it) is let through.
pub fn module_ok(url: &str) -> bool {
    let plain = url.bytes().all(|c| c.is_ascii_graphic() && !b"\"'\\<>`".contains(&c));
    plain && origin(url).is_some_and(|o| o.starts_with("https://") || o.starts_with("http://localhost"))
}

/// `module`: the address Live Settings names for the component, if any; else `bundled`, the app's own file (served at `module/{file}` beside the page).
pub fn render(present: bool, module: &str, bundled: Option<&str>, relay: Option<&str>, frames: &[String]) -> SiteResponse {
    let nonce = {
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD.encode(rand::random::<[u8; 16]>())
    };
    let module = if module_ok(module) { module } else { "" };
    // The origin the script comes from: the page's own unless the workspace named another, never a wildcard.
    let (module, module_origin) =
        if module.is_empty() { (bundled.unwrap_or_default(), "'self'".to_string()) } else { (module, origin(module).unwrap_or_default()) };
    // The relay: WebTransport and fetches on its https origin, the WebSocket fallback on the same host.
    let relay_origin = relay.and_then(origin).unwrap_or_default();
    let websocket = relay_origin.replacen("https://", "wss://", 1).replacen("http://", "ws://", 1);
    let ancestors = if frames.is_empty() { "'none'".to_string() } else { frames.join(" ") };
    let script = if present { "present" } else { "watch" };
    // The ticket offer and the questions panel are the watch page's alone: the presenter's page has neither.
    let html = PAGE
        .replace("__QA__", &if present { String::new() } else { format!("{TICKET}{QA}") })
        .replace("__NONCE__", &nonce)
        .replace("__MODULE__", module)
        .replace("__KIND__", script);
    let mut res = SiteResponse::text(200, "text/html; charset=utf-8", html);
    let csp = format!(
        "default-src 'none'; script-src 'nonce-{nonce}' 'wasm-unsafe-eval' {module_origin}; style-src 'unsafe-inline'; connect-src 'self' {relay_origin} {websocket} {module_origin}; \
         img-src data: blob:; media-src blob:; worker-src blob: {module_origin}; base-uri 'none'; form-action 'none'; frame-ancestors {ancestors}"
    );
    for (k, v) in [
        ("content-security-policy", csp.as_str()),
        ("cache-control", "no-store"),
        ("referrer-policy", "no-referrer"),
        ("x-content-type-options", "nosniff"),
        ("x-robots-tag", "noindex"),
        // The same origins, for the platform's own framing rule (BD-24).
        ("x-ferrum-frame-ancestors", &frames.join(" ")),
    ] {
        res.headers.push((k.into(), v.into()));
    }
    res
}

/// The watch page's questions panel: written in the markup, not by the script, so the presenter's page can leave it out.
const QA: &str = r#"<section id="qa" hidden><ul id="qa-list"></ul><div id="qa-poll"></div><form id="qa-form"><input id="qa-name" maxlength="80" placeholder="Your name (optional)" aria-label="Your name (optional)" autocomplete="off"><textarea id="qa-text" maxlength="500" rows="2" placeholder="Ask a question" aria-label="Ask a question"></textarea><button id="qa-send" type="submit">Ask</button></form><p id="qa-note" role="status" aria-live="polite"></p></section>"#;

/// Where a refused watcher of a ticketed broadcast buys a ticket (shown by the script only when the refusal says tickets are sold).
const TICKET: &str = r#"<section id="ticket" hidden><p id="ticket-price"></p><input id="ticket-email" type="email" maxlength="254" placeholder="Your email address" aria-label="Your email address" autocomplete="email"><button id="ticket-buy" type="button">Buy a ticket</button><p id="ticket-note" role="status" aria-live="polite"></p></section>"#;

const PAGE: &str = r#"<!doctype html>
<html><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><meta name="robots" content="noindex"><title></title>
<style>
:root{color-scheme:light dark;--bg:#fff;--fg:#1f2328;--muted:#57606a}
@media (prefers-color-scheme:dark){:root{--bg:#0d1117;--fg:#e6edf3;--muted:#8d96a0}}
html,body{margin:0;height:100%;background:var(--bg);color:var(--fg);font:15px/1.5 system-ui,-apple-system,"Segoe UI",sans-serif}
main{min-height:100%;display:flex;flex-direction:column;align-items:center;justify-content:center;gap:12px;padding:16px;box-sizing:border-box}
#stage{width:100%;max-width:1280px}#stage canvas,#stage video{width:100%;height:auto;background:#000;display:block;aspect-ratio:16/9}
#words{text-align:center;max-width:40em;overflow-wrap:anywhere}#words a{color:inherit}
#qa{width:100%;max-width:40em;display:flex;flex-direction:column;gap:8px;font-size:14px;overflow-wrap:anywhere}#qa[hidden]{display:none}
#qa ul{margin:0;padding-left:1.2em}#qa form{display:flex;flex-direction:column;gap:6px}
#qa input,#qa textarea{font:inherit;color:inherit;background:transparent;border:1px solid var(--muted);border-radius:4px;padding:4px 6px;width:100%;box-sizing:border-box}
#qa button{font:inherit;color:inherit;cursor:pointer;padding:4px 10px}#qa-poll button{display:block;margin:4px 0;width:100%;text-align:left}
#qa-note,#ticket-note{margin:0;color:var(--muted)}
#ticket{display:flex;flex-direction:column;gap:8px;max-width:24em;width:100%}#ticket[hidden]{display:none}#ticket input{font:inherit;color:inherit;background:transparent;border:1px solid var(--muted);border-radius:4px;padding:4px 6px}
#ticket button{font:inherit;color:inherit;cursor:pointer;padding:4px 10px}#ticket p{margin:0}
</style></head>
<body><main><div id="stage" hidden></div><div id="words" role="status" aria-live="polite"></div>__QA__</main>
<script nonce="__NONCE__">
(() => {
  const kind = "__KIND__";
  const parts = location.pathname.split('/').filter(Boolean);
  const id = parts.pop(); parts.pop();
  const base = '/' + parts.join('/');
  const link = new URLSearchParams(location.hash.slice(1)).get('k');
  let seat = null;
  try { seat = sessionStorage.getItem('live-seat'); if (!seat) { seat = crypto.randomUUID().replace(/-/g, ''); sessionStorage.setItem('live-seat', seat); } } catch (e) { seat = crypto.randomUUID().replace(/-/g, ''); }
  const words = document.getElementById('words'), stage = document.getElementById('stage');
  const say = (text, replay, replayText) => {
    words.textContent = text || '';
    if (replay) { const a = document.createElement('a'); a.href = replay; a.rel = 'noopener'; a.textContent = replayText || replay; words.append(document.createElement('br'), a); }
  };
  const call = async (path, extra) => {
    const res = await fetch(base + '/broadcasts/' + id + path, { method: 'POST', credentials: 'same-origin', headers: { 'content-type': 'application/json' }, body: JSON.stringify(Object.assign({ link, seat }, extra || {})) });
    let body = {}; try { body = await res.json(); } catch (e) {}
    return { ok: res.ok, status: res.status, body };
  };
  const first = kind === 'present' ? '/publish' : '/watch';
  const again = kind === 'present' ? '/publish/refresh' : '/watch/refresh';
  let el = null, timer = null, defined = null;
  const mod = "__MODULE__";
  const define = () => defined || (defined = import(/^https:|^http:/.test(mod) ? mod : base + '/module/' + mod));
  const show = async (o) => {
    await define();
    const e = o.element;
    if (!el) {
      el = document.createElement(e.tag);
      for (const [k, v] of e.attrs) el.setAttribute(k, v);
      if (e.child) { const c = document.createElement(e.child.split(' ')[0]); if (e.child.startsWith('video')) { c.muted = true; c.autoplay = true; } el.append(c); }
      el.setAttribute(e.name_attr, o.name);
      stage.append(el); stage.hidden = false;
    }
    el.setAttribute(e.url_attr, o.url);
    say('');
  };
  // Questions and polls (watch page only): the panel shows while a seat is held and the broadcast is live.
  const qa = document.getElementById('qa');
  const voted = new Set();
  let qaTimer = null;
  const qaNote = (text) => { document.getElementById('qa-note').textContent = text || ''; };
  const stopQa = () => { clearInterval(qaTimer); qaTimer = null; if (qa) qa.hidden = true; };
  const renderFeed = (f) => {
    const list = document.getElementById('qa-list'); list.replaceChildren();
    for (const q of f.questions || []) {
      if (q.status !== 'Shown' && q.status !== 'Answered') continue;
      const li = document.createElement('li');
      li.textContent = q.text + (q.name ? ' - ' + q.name : '') + (q.status === 'Answered' ? ' (answered)' : '');
      list.append(li);
    }
    const box = document.getElementById('qa-poll'); box.replaceChildren();
    const p = f.poll; if (!p) return;
    const head = document.createElement('strong'); head.textContent = p.question; box.append(head);
    const done = (p.mine !== null && p.mine !== undefined) || voted.has(p.id);
    p.options.forEach((o, i) => {
      const b = document.createElement('button'); b.type = 'button'; b.disabled = done;
      b.textContent = o + (done ? ' (' + (p.counts[i] || 0) + ')' : '');
      if (p.mine === i) b.setAttribute('aria-pressed', 'true');
      b.addEventListener('click', () => vote(p.id, i));
      box.append(b);
    });
  };
  const refreshQa = async () => {
    if (document.visibilityState !== 'visible') return;
    let r; try { r = await call('/feed'); } catch (e) { return; }
    if (r.ok) renderFeed(r.body); else if (r.status === 404 || r.status === 409) stopQa();
  };
  const startQa = () => { if (!qa) return; qa.hidden = false; if (!qaTimer) { qaTimer = setInterval(refreshQa, 5000); refreshQa(); } };
  const vote = async (poll, option) => {
    let r; try { r = await call('/vote', { poll, option }); } catch (e) { qaNote('Your vote was not counted. Try again.'); return; }
    if (r.ok) { voted.add(poll); qaNote(''); await refreshQa(); } else qaNote(r.body.message || 'Your vote was not counted.');
  };
  if (qa) document.getElementById('qa-form').addEventListener('submit', async (ev) => {
    ev.preventDefault();
    const send = document.getElementById('qa-send'), text = document.getElementById('qa-text');
    if (send.disabled || !text.value.trim()) return;
    send.disabled = true;
    try {
      const r = await call('/ask', { text: text.value, name: document.getElementById('qa-name').value });
      if (r.ok) { text.value = ''; qaNote('Sent. A moderator will show it.'); } else qaNote(r.body.message || 'Your question was not sent.');
    } catch (e) { qaNote('Your question was not sent. Try again.'); }
    send.disabled = false;
  });
  // Tickets (watch page only): offered when the refusal says the broadcast sells them.
  const tk = document.getElementById('ticket');
  if (tk) document.getElementById('ticket-buy').addEventListener('click', async () => {
    const buy = document.getElementById('ticket-buy'), note = document.getElementById('ticket-note'), email = document.getElementById('ticket-email').value.trim();
    if (!email || buy.disabled) return;
    buy.disabled = true; note.textContent = '';
    try {
      const r = await call('/ticket', { email });
      if (r.ok && /^https?:\/\//.test(r.body.pay_url || '')) { location.href = r.body.pay_url; return; }
      note.textContent = r.body.message || 'A ticket could not be asked for.';
    } catch (e) { note.textContent = 'A ticket could not be asked for. Try again.'; }
    buy.disabled = false;
  });
  const offerTicket = (o) => {
    if (!tk) return;
    document.getElementById('ticket-price').textContent = 'A ticket costs ' + o.price + (o.currency ? ' ' + o.currency : '') + '.';
    tk.hidden = false;
  };
  const loop = async (path) => {
    clearTimeout(timer);
    let r;
    try { r = await call(path); } catch (e) { timer = setTimeout(() => loop(path), 5000); return; }
    const b = r.body;
    if (r.ok && b.token) { if (tk) tk.hidden = true; await show(b); startQa(); timer = setTimeout(() => loop(again), Math.max(5, b.refresh_in) * 1000); return; }
    if (r.ok && b.status) {
      stopQa();
      document.title = b.title || '';
      say(b.text, b.replay_url, b.replay_text);
      if (b.status === 'Scheduled') timer = setTimeout(() => loop(first), 10000);
      if (el && b.status !== 'Live') { el.remove(); el = null; stage.hidden = true; }
      return;
    }
    stopQa();
    say(b.message || '');
    if (path === first && b.ticket) offerTicket(b.ticket);
    if (path === again) { el && el.remove(); el = null; stage.hidden = true; if (r.status === 404 || r.status === 409) return; }
    if (r.status === 503 || r.status === 429) timer = setTimeout(() => loop(first), 15000);
  };
  window.addEventListener('pagehide', () => { if (kind === 'watch') navigator.sendBeacon(base + '/broadcasts/' + id + '/watch/leave', new Blob([JSON.stringify({ link, seat })], { type: 'application/json' })); });
  loop(first);
})();
</script></body></html>
"#;
