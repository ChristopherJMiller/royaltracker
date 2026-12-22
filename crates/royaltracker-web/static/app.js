// Cruise Tracker Mini App — Preact + HTM, no build step.
// All views in one file for now; split into modules if it grows past ~800 lines.

import { h, render } from "https://esm.sh/preact@10.25.4";
import { useState, useEffect, useMemo, useRef, useCallback }
  from "https://esm.sh/preact@10.25.4/hooks";
import htm from "https://esm.sh/htm@3.1.1";

const html = htm.bind(h);

// ─── constants ───────────────────────────────────────────────────────────────

const tg = window.Telegram?.WebApp;
if (tg) { tg.ready(); tg.expand(); }
const initData = tg?.initData || "";

// Native controls (the <select> option list, number spinners, scrollbars) are
// drawn from the page's color-scheme, not our tg-* colors, so mirror
// Telegram's light/dark and follow it when the user switches themes.
const applyColorScheme = () => {
  document.documentElement.style.colorScheme = tg?.colorScheme === "dark" ? "dark" : "light";
};
applyColorScheme();
tg?.onEvent?.("themeChanged", applyColorScheme);

const BRAND_LABEL = { royal: "Royal Caribbean", celebrity: "Celebrity", princess: "Princess" };

const shipName = (b) => b.ship_name || b.ship_code;
const brandLabel = (b) => BRAND_LABEL[b] || b;
// Deck number from a Royal/Celebrity cabin number (D+NNN encoding). Mirrors
// `deck_of_cabin` in royaltracker-types. Returns null for GTY / non-cabins.
const deckOf = (cabin) => {
  if (!cabin || !/^\d{4,}$/.test(cabin)) return null;
  const d = parseInt(cabin.slice(0, -3), 10);
  return d >= 1 && d <= 25 ? d : null;
};
const fmtSailDate = (iso) =>
  new Date(iso + "T12:00:00Z").toLocaleDateString(undefined,
    { year: "numeric", month: "long", day: "numeric" });
const fmtShortDate = (iso) =>
  new Date(iso + "T12:00:00Z").toLocaleDateString(undefined, { month: "short", day: "numeric" });
const daysUntil = (iso) => {
  const days = Math.round((new Date(iso + "T12:00:00Z").getTime() - Date.now()) / 86400000);
  if (days < 0) return `${-days} days ago`;
  if (days === 0) return "today!";
  if (days === 1) return "tomorrow";
  return `${days} days away`;
};
// Mirrors `format_money` in royaltracker-types: no currency or USD → "$x.xx",
// anything else → "CUR x.xx".
const moneyPrefix = (cur) => (!cur || cur === "USD" ? "$" : `${cur} `);
const fmtMoney = (v, cur) => `${moneyPrefix(cur)}${v.toFixed(2)}`;
// No sale running → only the list price is set; that's what it sells for.
const priceText = (r) => {
  const label = r.price_label || r.base_price_label;
  return label
    ? `${label}${r.unit_label ? ` · ${r.unit_label}` : ""}`
    : (r.starting_price ? `${r.starting_price} ${r.currency || ""}` : "no price yet");
};

const tgColor = (varName, fallback) => {
  const c = getComputedStyle(document.body).getPropertyValue(varName).trim();
  return c || fallback;
};
const fmtDateTime = (iso) =>
  new Date(iso).toLocaleString(undefined, {
    month: "short", day: "numeric", year: "numeric",
    hour: "numeric", minute: "2-digit",
  });
const fmtDateShort = (iso) =>
  new Date(iso).toLocaleDateString(undefined, { month: "short", day: "numeric" });
// Prices refresh daily, so a tracked price that's missed ~2+ refreshes is worth
// flagging — a silently-failed scrape writes no snapshot and would otherwise
// look like the current price. Returns null when fresh (stay quiet).
const staleness = (iso) => {
  if (!iso) return "not checked yet";
  const days = Math.floor((Date.now() - new Date(iso).getTime()) / 86400000);
  return days >= 2 ? `checked ${days}d ago` : null;
};

// ─── API ─────────────────────────────────────────────────────────────────────

async function api(path, opts = {}) {
  const headers = { "X-Telegram-Init-Data": initData, ...(opts.headers || {}) };
  if (opts.body && typeof opts.body !== "string") {
    headers["Content-Type"] = "application/json";
    opts.body = JSON.stringify(opts.body);
  }
  const r = await fetch(path, { ...opts, headers });
  if (!r.ok) {
    const text = await r.text().catch(() => r.statusText);
    throw new Error(`${r.status}: ${text}`);
  }
  return r.status === 204 ? null : await r.json();
}

// ─── shared hooks ────────────────────────────────────────────────────────────

function useBackButton(handler, deps) {
  useEffect(() => {
    if (!handler || !tg?.BackButton) return;
    tg.BackButton.show();
    tg.BackButton.onClick(handler);
    return () => {
      tg.BackButton.offClick(handler);
      tg.BackButton.hide();
    };
  // eslint-disable-next-line
  }, deps);
}

// ─── components ──────────────────────────────────────────────────────────────

function Header({ user, onAccounts }) {
  const sub = user && (user.accounts || []).length > 0
    ? `${user.tg_first_name || user.tg_username || "you"} · ${(user.accounts || []).map((a) => a.label).join(" + ")}`
    : "Welcome — link a cruise account to begin.";
  return html`
    <header class="flex items-center justify-between">
      <div>
        <h1 class="text-xl font-semibold">🛳️ Cruise Tracker</h1>
        <p class="text-sm text-tg-hint">${sub}</p>
      </div>
      ${user && onAccounts && html`<button onClick=${onAccounts} class="text-tg-link text-sm">Accounts</button>`}
    </header>`;
}

function AccountForm({ onLinked, lines }) {
  const [line, setLine] = useState(lines[0][0]);
  const [login, setLogin] = useState("");
  const [password, setPassword] = useState("");
  const [status, setStatus] = useState({ tone: "hint", text: "" });
  const [busy, setBusy] = useState(false);

  async function submit(e) {
    e.preventDefault();
    setBusy(true);
    setStatus({ tone: "hint", text: "Linking…" });
    try {
      const r = await api("/api/register", { method: "POST", body: { cruise_line: line, login, password } });
      if (r.login_ok) {
        tg?.HapticFeedback?.notificationOccurred?.("success");
        setStatus({ tone: "hint", text: `✅ Linked. ${r.bookings_discovered} booking(s) found.` });
        setPassword("");
        await onLinked();
      } else {
        tg?.HapticFeedback?.notificationOccurred?.("warning");
        setStatus({ tone: "warn", text: r.message });
      }
    } catch (err) {
      tg?.HapticFeedback?.notificationOccurred?.("error");
      setStatus({ tone: "err", text: err.message });
    } finally {
      setBusy(false);
    }
  }

  const toneClass = {
    hint: "text-tg-hint", warn: "text-yellow-500", err: "text-red-500",
  }[status.tone];

  return html`
    <section class="space-y-3">
      <div class="bg-tg-secondary rounded-lg p-4 space-y-3">
        <h2 class="text-lg font-medium">Link a cruise account</h2>
        <p class="text-sm text-tg-hint">
          Choose a cruise line and enter your login. Your password is
          encrypted at rest and only used to fetch your personalized add-on prices
          on your behalf, once per day.
        </p>
        <form onSubmit=${submit} class="space-y-3" autocomplete="on">
          <label class="block">
            <span class="text-sm">Cruise line</span>
            <span class="relative mt-1 block">
              <select value=${line} onChange=${(e) => setLine(e.target.value)}
                      class="w-full appearance-none bg-tg-bg text-tg-text rounded-lg pl-3 pr-9 py-2 border border-tg-hint/30
                             focus:outline-none focus:ring-2 focus:ring-tg-button">
                ${lines.map(([k, label]) => html`
                  <option key=${k} value=${k} class="bg-tg-bg text-tg-text">${label}</option>`)}
              </select>
              <span aria-hidden="true"
                    class="pointer-events-none absolute inset-y-0 right-3 flex items-center text-tg-hint">▾</span>
            </span>
          </label>
          <label class="block">
            <span class="text-sm">${line === "princess" ? "Login ID or email" : "Login (email)"}</span>
            <input type=${line === "rcg" ? "email" : "text"} required autocomplete="username" value=${login}
                   onInput=${(e) => setLogin(e.target.value)}
                   class="mt-1 w-full bg-tg-bg text-tg-text rounded-lg px-3 py-2 border border-tg-hint/30
                          focus:outline-none focus:ring-2 focus:ring-tg-button" />
          </label>
          <label class="block">
            <span class="text-sm">Password</span>
            <input type="password" required autocomplete="current-password" value=${password}
                   onInput=${(e) => setPassword(e.target.value)}
                   class="mt-1 w-full bg-tg-bg text-tg-text rounded-lg px-3 py-2 border border-tg-hint/30
                          focus:outline-none focus:ring-2 focus:ring-tg-button" />
          </label>
          ${line === "rcg" && html`<p class="text-xs text-tg-hint">
            One Royal Caribbean account works for both Royal and Celebrity — I'll find
            bookings across both brands automatically.
          </p>`}
          <button type="submit" disabled=${busy}
                  class="w-full bg-tg-button text-tg-btext rounded-lg px-3 py-2.5 font-medium hover:opacity-90 transition disabled:opacity-50">
            ${busy ? "Linking…" : "Link account"}
          </button>
          <p class="text-sm ${toneClass}">${status.text}</p>
        </form>
      </div>
    </section>`;
}

// Part A exposes Royal Caribbean & Celebrity only; Task 12 adds Princess.
const LINES = [["rcg", "Royal Caribbean & Celebrity"], ["princess", "Princess"]];

function AccountsView({ lines, onBack, onChanged }) {
  const [accounts, setAccounts] = useState(null);
  const [adding, setAdding] = useState(false);
  const [err, setErr] = useState(null);

  const load = useCallback(async () => {
    try { setAccounts(await api("/api/accounts")); setErr(null); }
    catch (e) { setErr(e.message); }
  }, []);
  useEffect(() => { load(); }, [load]);
  useBackButton(onBack, []);

  async function remove(a) {
    if (!confirm(`Remove your ${a.label} account? Its bookings stop being tracked for you.`)) return;
    try {
      await api(`/api/accounts/${encodeURIComponent(a.cruise_line)}`, { method: "DELETE" });
      tg?.HapticFeedback?.notificationOccurred?.("success");
    } catch (e) {
      tg?.HapticFeedback?.notificationOccurred?.("error");
      alert(`Failed: ${e.message}`);
      return;
    }
    // The DELETE succeeded; a reload failure must not read as a removal failure.
    try { await load(); await onChanged(); } catch (e) { console.error(e); }
  }

  return html`
    <section class="space-y-3">
      <button onClick=${onBack} class="text-tg-link text-sm">← Back</button>
      <h2 class="text-sm uppercase tracking-wide text-tg-hint">Linked accounts</h2>
      ${err && html`<p class="text-sm text-red-500">${err}</p>`}
      ${accounts && accounts.length === 0 && html`<p class="text-sm text-tg-hint">No linked accounts.</p>`}
      ${(accounts || []).map((a) => html`
        <div key=${a.cruise_line} class="bg-tg-secondary rounded-lg p-4 flex items-center justify-between gap-2">
          <div class="min-w-0">
            <div class="font-medium">${a.label} · ${a.login}</div>
            <div class="text-xs text-tg-hint break-words">
              ${!a.active ? "⏸ inactive" : a.last_login_error ? `⚠ ${a.last_login_error}` : "✅"}
            </div>
          </div>
          <button onClick=${() => remove(a)} class="text-red-500 text-sm">Remove</button>
        </div>`)}
      ${adding
        ? html`<${AccountForm} lines=${lines}
                 onLinked=${async () => { setAdding(false); await load(); await onChanged(); }} />`
        : html`<button onClick=${() => setAdding(true)}
                       class="w-full bg-tg-button text-tg-btext rounded-lg px-3 py-2.5 font-medium">
                 Add account
               </button>`}
    </section>`;
}

// Displayed vs "hidden" stateroom. For a guarantee (GTY) booking we surface the
// real cabin the reservation is currently assigned to — recovered from the
// order records even though Royal still shows "GTY". `detailed` adds an
// explanatory aside on the booking screen; the list card stays terse.
function Stateroom({ booking, detailed }) {
  const displayed = booking.stateroom;             // "GTY" | "12169" | null
  const hidden = booking.assigned_stateroom;       // "10601" | null
  // Set once Royal started masking the room: `hidden` is then the last one we saw.
  const hiddenSince = booking.assigned_hidden_since; // "2026-11-04" | null
  if (!displayed && !hidden) return null;
  const isGty = displayed === "GTY" || (!displayed && !!hidden);
  const room = hidden || (displayed && displayed !== "GTY" ? displayed : null);
  const deck = deckOf(room);
  // Princess names its decks ("Dolphin") and its cabin numbers carry no deck number.
  const deckLabel = deck ? `Deck ${deck}` : booking.deck_name ? `${booking.deck_name} deck` : null;
  const deckTag = deckLabel ? html`<span class="text-tg-hint"> · ${deckLabel}</span>` : "";

  if (isGty && hidden) {
    const note = hiddenSince
      ? (detailed ? `· last room we saw (Royal hid it ${fmtShortDate(hiddenSince)})` : "· last seen")
      : (detailed ? "· assigned cabin (Royal still shows GTY)" : "· assigned");
    return html`
      <span class="inline-flex items-center gap-1 flex-wrap">
        <span>🛏</span>
        <span class="line-through opacity-50">GTY</span>
        <span aria-hidden="true">→</span>
        <span class="font-semibold">${hidden}${hiddenSince ? "?" : ""}</span>${deckTag}
        <span class="text-tg-hint">${note}</span>
      </span>`;
  }
  if (isGty) {
    return html`<span>🛏 <span class="opacity-70">GTY</span>${detailed
      ? html` <span class="text-tg-hint">· cabin not assigned yet</span>`
      : ""}</span>`;
  }
  return html`<span>🛏 Cabin <span class="font-semibold">${displayed || hidden}</span>${deckTag}</span>`;
}

function BookingsList({ bookings, onOpen, onRefresh }) {
  const [refreshing, setRefreshing] = useState(false);
  const [refreshLabel, setRefreshLabel] = useState("↻ Refresh");

  async function refresh() {
    setRefreshing(true);
    setRefreshLabel("↻ refreshing…");
    try {
      const r = await api("/api/refresh", { method: "POST" });
      tg?.HapticFeedback?.notificationOccurred?.("success");
      setRefreshLabel(`↻ ${r.bookings_discovered} booking${r.bookings_discovered === 1 ? "" : "s"}`);
      await onRefresh();
    } catch (e) {
      tg?.HapticFeedback?.notificationOccurred?.("error");
      setRefreshLabel("↻ failed");
    } finally {
      setRefreshing(false);
      setTimeout(() => setRefreshLabel("↻ Refresh"), 2000);
    }
  }

  return html`
    <section class="space-y-3">
      <div class="flex items-center justify-between">
        <h2 class="text-sm uppercase tracking-wide text-tg-hint">Your bookings</h2>
        <button onClick=${refresh} disabled=${refreshing} class="text-tg-link text-sm">${refreshLabel}</button>
      </div>
      <div class="space-y-2">
        ${bookings.length === 0
          ? html`<div class="bg-tg-secondary rounded-lg p-4 text-sm text-tg-hint">
              No upcoming bookings — tap <em>↻ Refresh</em> to pull them from your account.
              Cruises that have ended are hidden.
            </div>`
          : bookings.map((b) => html`
              <button key=${b.reservation_id} onClick=${() => onOpen(b)}
                      class="w-full text-left bg-tg-secondary rounded-lg p-4 hover:bg-opacity-70 transition">
                <div class="flex justify-between items-start gap-2">
                  <div>
                    <div class="font-semibold">${shipName(b)}</div>
                    <div class="text-sm text-tg-hint">
                      ${[b.nights && `${b.nights} night${b.nights === 1 ? "" : "s"}`, fmtSailDate(b.sail_date)].filter(Boolean).join(" · ")}
                    </div>
                    ${(b.stateroom || b.assigned_stateroom) &&
                      html`<div class="text-xs mt-0.5"><${Stateroom} booking=${b} /></div>`}
                  </div>
                  <div class="text-right">
                    <div class="text-xs text-tg-hint">${brandLabel(b.brand)}</div>
                    <div class="text-xs text-tg-hint mt-0.5">${b.sailing_now ? "⛴ sailing now" : daysUntil(b.sail_date)}</div>
                  </div>
                </div>
              </button>`)
        }
      </div>
    </section>`;
}

function sharedWithLabel(sharedWith) {
  if (!sharedWith || sharedWith.length === 0) return null;
  const named = sharedWith.map((s) => s.display).filter(Boolean);
  if (named.length === sharedWith.length && named.length > 0) {
    return `👥 Booking shared with ${named.join(", ")}`;
  }
  const others = sharedWith.length;
  return `👥 Booking shared with ${others} other${others === 1 ? "" : "s"}`;
}

function BookingHeader({ booking }) {
  const nights = booking.nights ? `${booking.nights} night${booking.nights === 1 ? "" : "s"}` : "";
  const shared = sharedWithLabel(booking.shared_with);
  return html`
    <div class="bg-tg-secondary rounded-lg p-4 space-y-1">
      <div class="flex justify-between items-start">
        <div>
          <div class="text-lg font-semibold">${shipName(booking)}</div>
          <div class="text-sm text-tg-hint">${[nights, fmtSailDate(booking.sail_date)].filter(Boolean).join(" · ")}</div>
          <div class="text-xs text-tg-hint mt-1">${booking.sailing_now
            ? "⛴ Sailing now · price checks have stopped"
            : daysUntil(booking.sail_date)}</div>
        </div>
        <div class="text-xs text-tg-hint">${brandLabel(booking.brand)}</div>
      </div>
      ${(booking.stateroom || booking.assigned_stateroom)
        ? html`<div class="text-sm pt-1"><${Stateroom} booking=${booking} detailed=${true} /></div>`
        : null}
      ${booking.cabin_category
        ? html`<div class="text-xs text-tg-hint">${booking.cabin_category}</div>`
        : null}
      ${shared ? html`<div class="text-xs text-tg-hint pt-1">${shared}</div>` : null}
    </div>`;
}

// What the cabin paid against today's price, for an item it has booked.
function BookedRow({ booked }) {
  if (!booked) return null;
  return html`
    <div class="flex flex-wrap items-center gap-1.5 mt-1">
      <span class="text-xs font-medium rounded-full px-2 py-0.5 border border-tg-hint/40">
        Booked ${booked.paid_label}
      </span>
      ${booked.status === "cheaper" && html`
        <span class="text-xs font-medium rounded-full px-2 py-0.5 bg-blue-100 text-blue-900">
          Save ${booked.savings_label} if you rebook
        </span>`}
      ${booked.status === "same" && html`<span class="text-xs text-tg-hint">same price</span>`}
      ${booked.status === "paid_less" && html`<span class="text-xs text-tg-hint">you paid less</span>`}
    </div>`;
}

// Stock from the latest snapshot: "Sold out", "Only 2 left", "41 left", plus
// the seats in each departure when there are several. Nothing for an item the
// line doesn't limit (drinks, Wi-Fi) or doesn't report on (Princess).
function StockRow({ stock }) {
  if (!stock) return null;
  let text = null;
  if (stock.level === "sold_out") text = "Sold out";
  else if (stock.left != null) text = stock.level === "low" ? `Only ${stock.left} left` : `${stock.left} left`;
  if (!text) return null;
  const tone = stock.level === "sold_out" ? "bg-red-100 text-red-900"
    : stock.level === "low" ? "bg-amber-100 text-amber-900"
    : "border border-tg-hint/40";
  return html`
    <div class="flex flex-wrap items-center gap-1.5 mt-1">
      <span class="text-xs font-medium rounded-full px-2 py-0.5 ${tone}">${text}</span>
      ${stock.departures.length > 1 && html`
        <span class="text-xs text-tg-hint">${stock.departures.join(" · ")} per departure</span>`}
    </div>`;
}

function alertSummary(w, cur) {
  if (w.alert_mode === "below_paid") {
    return "🔔 below what you paid";
  }
  if (w.alert_mode === "below_threshold" && w.alert_threshold != null) {
    return `🔔 below ${fmtMoney(w.alert_threshold, cur)}`;
  }
  return "🔔 any drop";
}

function WatchedList({ watched, booking, onOpen, onRemove }) {
  const mine = watched.filter((w) => w.reservation_id === booking.reservation_id);
  if (mine.length === 0) return null;
  return html`
    <div class="space-y-2">
      <h3 class="text-sm uppercase tracking-wide text-tg-hint">Tracking</h3>
      ${mine.map((w) => {
        // Price checks stop once the ship sails, so age isn't a warning then.
        const stale = booking.sailing_now ? null : staleness(w.latest_fetched_at);
        return html`
        <div key=${w.id} class="bg-tg-secondary rounded-lg p-3 flex items-stretch gap-2">
          <button onClick=${() => onOpen(w)} class="flex-1 text-left hover:opacity-80 transition">
            <div class="flex justify-between">
              <span class="font-medium">${w.label || w.product_code}</span>
              <span class="text-tg-hint text-sm">
                ${w.latest_price != null ? fmtMoney(w.latest_price, booking.currency) : "—"}
              </span>
            </div>
            <${StockRow} stock=${w.stock} />
            <${BookedRow} booked=${w.booked} />
            <div class="text-xs text-tg-hint mt-1">
              ${alertSummary(w, booking.currency)} · ${stale ? html`<span class="text-yellow-500">⚠ ${stale}</span> · ` : ""}tap for chart →
            </div>
          </button>
          <button onClick=${() => onRemove(w)}
                  title="Stop tracking"
                  class="px-2 text-tg-hint hover:text-red-500 transition self-stretch">
            🗑️
          </button>
        </div>`;
      })}
    </div>`;
}

function CatalogBrowser({ booking, catalog, onAdd, onRefreshCatalog }) {
  const [refreshing, setRefreshing] = useState(false);
  const [refreshLabel, setRefreshLabel] = useState("↻ Refresh catalog");
  const [search, setSearch] = useState("");
  const [openCategory, setOpenCategory] = useState(null);

  const categories = useMemo(() => {
    const m = new Map();
    for (const p of catalog) {
      const c = m.get(p.category_id) || { id: p.category_id, name: p.category_name, n: 0 };
      c.n += 1; m.set(p.category_id, c);
    }
    return [...m.values()].sort((a, b) => a.name.localeCompare(b.name));
  }, [catalog]);

  const searchHits = useMemo(() => {
    const q = search.trim().toLowerCase();
    if (q.length < 2) return null;
    return catalog
      .filter((p) =>
        p.title.toLowerCase().includes(q) ||
        (p.category_name || "").toLowerCase().includes(q))
      .slice(0, 30);
  }, [search, catalog]);

  const productsInCategory = useMemo(
    () => openCategory ? catalog.filter((p) => p.category_id === openCategory) : [],
    [openCategory, catalog],
  );

  async function refresh() {
    setRefreshing(true);
    setRefreshLabel("↻ fetching…");
    try {
      const r = await api("/api/catalog/refresh", {
        method: "POST",
        body: { reservation_id: booking.reservation_id },
      });
      tg?.HapticFeedback?.notificationOccurred?.("success");
      setRefreshLabel(`↻ ${r.products_persisted} product${r.products_persisted === 1 ? "" : "s"}`);
      await onRefreshCatalog();
    } catch (e) {
      tg?.HapticFeedback?.notificationOccurred?.("error");
      setRefreshLabel("↻ failed");
    } finally {
      setRefreshing(false);
      setTimeout(() => setRefreshLabel("↻ Refresh catalog"), 2500);
    }
  }

  const productCard = (r) => html`
    <button key=${r.product_code} onClick=${() => onAdd(r)}
            class="w-full text-left bg-tg-secondary rounded-lg p-3 hover:bg-opacity-70">
      <div class="font-medium">${r.title}</div>
      <div class="text-xs text-tg-hint">${r.category_name} · ${priceText(r)}</div>
    </button>`;

  let body;
  if (searchHits) {
    body = searchHits.length === 0
      ? html`<p class="text-sm text-tg-hint">No matches.</p>`
      : html`<div class="space-y-2">${searchHits.map(productCard)}</div>`;
  } else if (openCategory) {
    body = html`
      <div class="space-y-2">
        <button onClick=${() => setOpenCategory(null)} class="text-tg-link text-sm">← All categories</button>
        ${productsInCategory.map(productCard)}
      </div>`;
  } else if (categories.length === 0) {
    body = html`<p class="text-sm text-tg-hint">No products cached yet. Tap <em>↻ Refresh catalog</em>.</p>`;
  } else {
    body = html`
      <div class="grid grid-cols-2 gap-2">
        ${categories.map((c) => html`
          <button key=${c.id} onClick=${() => setOpenCategory(c.id)}
                  class="bg-tg-secondary rounded-lg p-3 text-left">
            <div class="font-medium text-sm">${c.name || c.id}</div>
            <div class="text-xs text-tg-hint">${c.n} product${c.n === 1 ? "" : "s"}</div>
          </button>`)}
      </div>`;
  }

  return html`
    <div class="space-y-2">
      <div class="flex items-center justify-between">
        <h3 class="text-sm uppercase tracking-wide text-tg-hint">Add a product</h3>
        <button onClick=${refresh} disabled=${refreshing} class="text-tg-link text-sm">${refreshLabel}</button>
      </div>
      <input type="search" placeholder="Search drinks, WiFi, excursions…" value=${search}
             onInput=${(e) => setSearch(e.target.value)}
             class="w-full bg-tg-secondary text-tg-text rounded-lg px-3 py-2 placeholder:text-tg-hint focus:outline-none focus:ring-2 focus:ring-tg-button" />
      ${body}
    </div>`;
}

// cruisedeckplans uses the ship name hyphenated as its slug
// (e.g. "Wonder-of-the-Seas", "Celebrity-Apex"). Only build links for ships we
// can name; unknown codes get no (would-be-404) link.
const cdpSlug = (booking) => {
  const name = booking.ship_name;
  return name ? name.replace(/\s+/g, "-") : null;
};
const openExternal = (url) => {
  if (!url) return;
  if (tg?.openLink) tg.openLink(url);
  else window.open(url, "_blank", "noopener");
};

// Derived location facts for the booking's cabin (deck, height tier, hedged
// notes) plus the embedded deck plan for the cabin's deck (hotlinked from
// cruisedeckplans, resolved via /api/deckplan) and photo/video search links.
function LocationPanel({ booking }) {
  const [showPlan, setShowPlan] = useState(false);
  const [plan, setPlan] = useState(null);      // { image_url, source_url }
  const [planErr, setPlanErr] = useState(null);
  if (!booking.deck) return null;

  const tier = booking.height_tier ? ` · ${booking.height_tier}` : "";
  // Princess decks have names ("Dolphin"); show it beside the number.
  const deckName = booking.deck_name ? ` (${booking.deck_name})` : "";
  const notes = booking.location_notes || [];
  const cabin = booking.assigned_stateroom
    || (booking.stateroom && booking.stateroom !== "GTY" ? booking.stateroom : null);
  const slug = cdpSlug(booking);
  const shipUrl = slug ? `https://www.cruisedeckplans.com/ships/${slug}` : null;

  async function togglePlan() {
    const next = !showPlan;
    setShowPlan(next);
    if (next && !plan && !planErr) {
      try {
        setPlan(await api(`/api/deckplan?ship=${encodeURIComponent(booking.ship_code)}&deck=${booking.deck}&brand=${encodeURIComponent(booking.brand)}`));
      } catch (e) {
        setPlanErr(e.message);
      }
    }
  }

  const imgSearch = `https://www.google.com/search?tbm=isch&q=${encodeURIComponent(shipName(booking) + (cabin ? " cabin " + cabin : " deck " + booking.deck + " stateroom"))}`;
  const vidSearch = `https://www.youtube.com/results?search_query=${encodeURIComponent(shipName(booking) + " deck " + booking.deck + " stateroom tour")}`;

  return html`
    <div class="bg-tg-secondary rounded-lg p-4 space-y-3">
      <div class="flex items-center justify-between">
        <h3 class="text-sm uppercase tracking-wide text-tg-hint">Location</h3>
        <span class="text-sm font-medium">🧭 Deck ${booking.deck}${deckName}${tier}</span>
      </div>
      ${notes.length > 0 && html`
        <ul class="text-xs text-tg-hint space-y-1 list-disc list-inside">
          ${notes.map((n) => html`<li key=${n}>${n}</li>`)}
        </ul>`}
      ${slug && html`
        <div class="space-y-2 pt-1">
          <button onClick=${togglePlan}
                  class="w-full bg-tg-button text-tg-btext rounded-lg px-3 py-2 text-sm font-medium hover:opacity-90 transition">
            ${showPlan
              ? "▲ Hide deck plan"
              : `🗺️ Show deck ${booking.deck} plan${cabin ? ` — find cabin ${cabin}` : ""}`}
          </button>
          ${showPlan && html`
            <div class="space-y-1">
              ${planErr
                ? html`<p class="text-xs text-red-500">Couldn't load deck plan: ${planErr}</p>`
                : !plan
                  ? html`<p class="text-xs text-tg-hint">Loading deck plan…</p>`
                  : html`
                    <div class="rounded-lg overflow-auto max-h-[28rem] bg-white border border-tg-hint/20">
                      <img src=${plan.image_url} loading="lazy"
                           alt=${`${shipName(booking)} deck ${booking.deck}`}
                           class="w-full h-auto" />
                    </div>
                    <p class="text-[10px] text-tg-hint">
                      ${cabin ? `Find cabin ${cabin} on the plan. ` : ""}Deck plan ©
                      <button onClick=${() => openExternal(plan.source_url)} class="text-tg-link underline">cruisedeckplans.com</button>
                    </p>`}
            </div>`}
          ${shipUrl && html`
            <button onClick=${() => openExternal(shipUrl)} class="text-tg-link text-xs">
              All ${shipName(booking)} deck plans →
            </button>`}
        </div>`}
      ${slug && html`
        <div class="space-y-1">
          <h4 class="text-xs uppercase tracking-wide text-tg-hint">Photos & videos</h4>
          <div class="grid grid-cols-2 gap-2">
            <button onClick=${() => openExternal(imgSearch)}
                    class="bg-tg-bg rounded-lg px-3 py-2 text-xs font-medium hover:opacity-80 transition border border-tg-hint/20">
              📷 Room photos
            </button>
            <button onClick=${() => openExternal(vidSearch)}
                    class="bg-tg-bg rounded-lg px-3 py-2 text-xs font-medium hover:opacity-80 transition border border-tg-hint/20">
              🎥 Video tours
            </button>
          </div>
        </div>`}
    </div>`;
}

function BookingView({ booking, watched, catalog, onBack, onOpenWatched, refreshWatched, refreshCatalog }) {
  useBackButton(onBack, [booking.reservation_id]);

  async function addWatched(r) {
    try {
      await api("/api/watched", {
        method: "POST",
        body: {
          reservation_id: r.reservation_id,
          category_prefix: r.category_id,
          product_code: r.product_code,
          label: r.title,
        },
      });
      tg?.HapticFeedback?.notificationOccurred?.("success");
      await refreshWatched();
    } catch (e) {
      tg?.HapticFeedback?.notificationOccurred?.("error");
      alert(`Failed: ${e.message}`);
    }
  }

  async function removeWatched(w) {
    if (!confirm(`Stop tracking "${w.label || w.product_code}"?`)) return;
    try {
      await api(`/api/watched/${w.id}`, { method: "DELETE" });
      tg?.HapticFeedback?.notificationOccurred?.("success");
      await refreshWatched();
    } catch (e) {
      tg?.HapticFeedback?.notificationOccurred?.("error");
      alert(`Failed: ${e.message}`);
    }
  }

  return html`
    <section class="space-y-4">
      <button onClick=${onBack} class="text-tg-link text-sm">← All bookings</button>
      <${BookingHeader} booking=${booking} />
      <${LocationPanel} booking=${booking} />
      <${WatchedList} watched=${watched} booking=${booking}
                      onOpen=${onOpenWatched} onRemove=${removeWatched} />
      ${!booking.sailing_now && html`
        <${CatalogBrowser} booking=${booking} catalog=${catalog}
                           onAdd=${addWatched} onRefreshCatalog=${refreshCatalog} />`}
    </section>`;
}

function AlertEditor({ watched, currency, onSaved }) {
  const [mode, setMode] = useState(watched.alert_mode || "any_drop");
  const [threshold, setThreshold] = useState(
    watched.alert_threshold != null ? String(watched.alert_threshold) : "",
  );
  const [busy, setBusy] = useState(false);
  const [status, setStatus] = useState("");

  async function save() {
    setBusy(true);
    setStatus("");
    try {
      const body = { alert_mode: mode };
      if (mode === "below_threshold") {
        const n = parseFloat(threshold);
        if (!Number.isFinite(n) || n <= 0) {
          setStatus("Enter a positive threshold.");
          setBusy(false);
          return;
        }
        body.alert_threshold = n;
      }
      await api(`/api/watched/${watched.id}/alert`, { method: "PUT", body });
      tg?.HapticFeedback?.notificationOccurred?.("success");
      setStatus("Saved.");
      await onSaved();
    } catch (e) {
      tg?.HapticFeedback?.notificationOccurred?.("error");
      setStatus(`Failed: ${e.message}`);
    } finally {
      setBusy(false);
    }
  }

  return html`
    <div class="bg-tg-secondary rounded-lg p-3 space-y-3">
      <h3 class="text-sm uppercase tracking-wide text-tg-hint">Alerts</h3>
      ${watched.booked && html`
        <label class="flex items-center gap-2 text-sm">
          <input type="radio" name="mode" value="below_paid"
                 checked=${mode === "below_paid"}
                 onChange=${() => setMode("below_paid")} />
          Below what you paid (${watched.booked.paid_label})
        </label>`}
      <label class="flex items-center gap-2 text-sm">
        <input type="radio" name="mode" value="any_drop"
               checked=${mode === "any_drop"}
               onChange=${() => setMode("any_drop")} />
        Any meaningful drop
      </label>
      <label class="flex items-center gap-2 text-sm">
        <input type="radio" name="mode" value="below_threshold"
               checked=${mode === "below_threshold"}
               onChange=${() => setMode("below_threshold")} />
        Only when below
        <span class="inline-flex items-center gap-1">
          <span>${moneyPrefix(currency).trim()}</span>
          <input type="number" step="0.01" min="0"
                 disabled=${mode !== "below_threshold"}
                 value=${threshold}
                 onInput=${(e) => setThreshold(e.target.value)}
                 placeholder="15.99"
                 class="w-24 bg-tg-bg text-tg-text rounded px-2 py-1 border border-tg-hint/30
                        focus:outline-none focus:ring-1 focus:ring-tg-button" />
        </span>
      </label>
      <p class="text-xs text-tg-hint">
        Threshold mode fires once when the price crosses below — no spam if it
        keeps dropping below the line.
      </p>
      ${watched.stock && !watched.booked && html`
        <p class="text-xs text-tg-hint">
          Whatever you pick, you also get a message when it comes back in stock
          after selling out, and once when it drops to its last few seats.
        </p>`}
      <button onClick=${save} disabled=${busy}
              class="w-full bg-tg-button text-tg-btext rounded-lg px-3 py-2 font-medium hover:opacity-90 transition disabled:opacity-50">
        ${busy ? "Saving…" : "Save alert"}
      </button>
      ${status && html`<p class="text-xs text-tg-hint">${status}</p>`}
    </div>`;
}

function ProductDetail({ watched, currency, onBack, onRemoved, refreshWatched }) {
  const [points, setPoints] = useState(null);
  const [error, setError] = useState(null);
  const canvasRef = useRef(null);
  const chartRef = useRef(null);

  useBackButton(onBack, [watched?.id]);

  async function stopTracking() {
    if (!confirm(`Stop tracking "${watched.label || watched.product_code}"?`)) return;
    try {
      await api(`/api/watched/${watched.id}`, { method: "DELETE" });
      tg?.HapticFeedback?.notificationOccurred?.("success");
      await refreshWatched();
      onRemoved();
    } catch (e) {
      tg?.HapticFeedback?.notificationOccurred?.("error");
      alert(`Failed: ${e.message}`);
    }
  }

  useEffect(() => {
    let alive = true;
    api(`/api/history/${watched.id}`)
      .then((p) => alive && setPoints(p))
      .catch((e) => alive && setError(e.message));
    return () => { alive = false; };
  }, [watched.id]);

  useEffect(() => {
    if (!points || points.length === 0 || !canvasRef.current) return;
    const ordered = [...points].reverse(); // oldest → newest
    const data = ordered.map((p) => ({
      x: p.fetched_at,                     // ISO timestamp; Chart's time axis would parse, but we use category
      y: p.adult_promo_price,
    }));
    const labels = ordered.map((p) => p.fetched_at);
    const accent = tgColor("--tg-theme-button-color", "#2481cc");
    const text   = tgColor("--tg-theme-text-color", "#000");
    const hint   = tgColor("--tg-theme-hint-color", "#999");
    const bg2    = tgColor("--tg-theme-secondary-bg-color", "#f1f1f1");

    chartRef.current?.destroy();
    chartRef.current = new Chart(canvasRef.current, {
      type: "line",
      data: {
        labels,
        datasets: [{
          label: "Adult promo",
          data: data.map((d) => d.y),
          tension: 0.25,
          borderColor: accent,
          backgroundColor: accent,
          pointRadius: 4,
          pointHoverRadius: 7,
          pointBackgroundColor: accent,
          pointBorderColor: bg2,
          pointBorderWidth: 2,
          fill: false,
        }],
      },
      options: {
        responsive: true,
        maintainAspectRatio: false,
        interaction: { mode: "index", intersect: false },
        plugins: {
          legend: { display: false },
          tooltip: {
            backgroundColor: bg2,
            titleColor: text,
            bodyColor: text,
            borderColor: hint + "55",
            borderWidth: 1,
            padding: 10,
            displayColors: false,
            callbacks: {
              title: (ctxs) => fmtDateTime(ctxs[0].label),
              label: (ctx) => {
                const v = ctx.parsed.y;
                if (v == null) return "no price";
                const idx = ctx.dataIndex;
                const prev = idx > 0 ? data[idx - 1].y : null;
                const delta = prev != null && v != null ? v - prev : null;
                const sign = delta == null ? "" : (delta > 0 ? " ▲" : (delta < 0 ? " ▼" : ""));
                const dtxt = delta == null ? "" : ` (${delta > 0 ? "+" : ""}${delta.toFixed(2)})`;
                return `${fmtMoney(v, currency)}${sign}${dtxt}`;
              },
            },
          },
        },
        scales: {
          x: {
            ticks: {
              color: hint,
              maxRotation: 0,
              autoSkipPadding: 16,
              callback: function (value) {
                return fmtDateShort(this.getLabelForValue(value));
              },
            },
            grid: { display: false },
          },
          y: {
            beginAtZero: false,
            ticks: {
              color: hint,
              callback: (v) => `${moneyPrefix(currency)}${v}`,
            },
            grid: { color: hint + "26" }, // ~15% alpha
          },
        },
      },
    });
    return () => chartRef.current?.destroy();
  }, [points, currency]);

  let meta = "loading…";
  if (error) meta = `error: ${error}`;
  else if (points && points.length === 0) meta = "No price history yet — wait for the daily scrape.";
  else if (points) {
    const data = points.map((p) => p.adult_promo_price).filter((x) => x != null);
    const last = data[0];
    const min = Math.min(...data);
    const max = Math.max(...data);
    const asOf = points[0]?.fetched_at ? ` · as of ${fmtDateShort(points[0].fetched_at)}` : "";
    meta = `${points.length} snapshots · last ${last?.toFixed(2)} · low ${min?.toFixed(2)} · high ${max?.toFixed(2)}${asOf}`;
  }

  return html`
    <section class="space-y-3">
      <button onClick=${onBack} class="text-tg-link text-sm">← Back</button>
      <h2 class="text-lg font-medium">${watched.label || watched.product_code}</h2>
      <p class="text-sm text-tg-hint">${meta}</p>
      <${StockRow} stock=${watched.stock} />
      <div class="bg-tg-secondary rounded-lg p-3">
        <canvas ref=${canvasRef} height="220"></canvas>
      </div>
      <${AlertEditor} watched=${watched} currency=${currency} onSaved=${refreshWatched} />
      <button onClick=${stopTracking}
              class="w-full bg-tg-secondary text-red-500 rounded-lg px-3 py-2 font-medium hover:opacity-80 transition">
        🗑️ Stop tracking
      </button>
    </section>`;
}

// ─── root ────────────────────────────────────────────────────────────────────

function App() {
  const [user, setUser] = useState(null);
  const [view, setView] = useState("loading");
  const [bookings, setBookings] = useState([]);
  const [watched, setWatched] = useState([]);
  const [catalog, setCatalog] = useState([]);
  const [selectedBooking, setSelectedBooking] = useState(null);
  const [selectedWatched, setSelectedWatched] = useState(null);

  const loadMe = useCallback(async () => {
    try {
      const me = await api("/api/me");
      setUser(me);
      return (me.accounts || []).length > 0;
    } catch (e) {
      if (/^403/.test(e.message)) { setUser(null); return false; }
      console.error(e);
      return false;
    }
  }, []);

  const loadBookings = useCallback(async () => {
    setBookings(await api("/api/bookings"));
  }, []);

  const loadWatched = useCallback(async () => {
    setWatched(await api("/api/watched"));
  }, []);

  const loadCatalog = useCallback(async (booking) => {
    setCatalog(await api(`/api/catalog/browse?reservation_id=${encodeURIComponent(booking.reservation_id)}`));
  }, []);

  const bootstrap = useCallback(async () => {
    const ok = await loadMe();
    if (!ok) { setView("register"); return; }
    await Promise.all([loadBookings(), loadWatched()]);
    setView("bookings");
  }, [loadMe, loadBookings, loadWatched]);

  // After linking/removing an account: zero accounts -> link form, else refresh in place.
  const accountsChanged = useCallback(async () => {
    const ok = await loadMe();
    if (!ok) { setBookings([]); setWatched([]); setView("register"); return; }
    await Promise.all([loadBookings(), loadWatched()]);
  }, [loadMe, loadBookings, loadWatched]);

  useEffect(() => { bootstrap(); }, [bootstrap]);

  async function openBooking(b) {
    setSelectedBooking(b);
    setView("booking");
    await loadCatalog(b);
  }

  let body;
  if (view === "loading") {
    body = html`<p class="text-sm text-tg-hint">loading…</p>`;
  } else if (view === "register") {
    body = html`<${AccountForm} lines=${LINES} onLinked=${bootstrap} />`;
  } else if (view === "accounts") {
    body = html`<${AccountsView} lines=${LINES} onBack=${() => setView("bookings")} onChanged=${accountsChanged} />`;
  } else if (view === "bookings") {
    body = html`<${BookingsList} bookings=${bookings}
                                  onOpen=${openBooking}
                                  onRefresh=${loadBookings} />`;
  } else if (view === "booking" && selectedBooking) {
    body = html`<${BookingView}
        booking=${selectedBooking}
        watched=${watched}
        catalog=${catalog}
        onBack=${() => { setSelectedBooking(null); setView("bookings"); }}
        onOpenWatched=${(w) => { setSelectedWatched(w); setView("detail"); }}
        refreshWatched=${loadWatched}
        refreshCatalog=${() => loadCatalog(selectedBooking)}
      />`;
  } else if (view === "detail" && selectedWatched) {
    // Re-resolve from `watched` so we pick up the latest alert config/price
    // after refreshWatched() runs in the detail view.
    const current = watched.find((w) => w.id === selectedWatched.id) || selectedWatched;
    const currency = bookings.find((b) => b.reservation_id === current.reservation_id)?.currency;
    body = html`<${ProductDetail} watched=${current} currency=${currency}
                                   onBack=${() => setView("booking")}
                                   onRemoved=${() => setView("booking")}
                                   refreshWatched=${loadWatched} />`;
  }

  return html`
    <div class="max-w-2xl mx-auto p-4 space-y-4">
      <${Header} user=${user} onAccounts=${view === "loading" || view === "accounts" ? null : () => setView("accounts")} />
      ${body}
    </div>`;
}

render(html`<${App} />`, document.getElementById("app"));
