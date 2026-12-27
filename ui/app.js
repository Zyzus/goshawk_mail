const invoke = window.__TAURI__?.core?.invoke;
const conversationCache = new Map();
const conversationCacheLimit = 4 * 1024 * 1024;
const conversationCacheEntries = 8;
const threadRows = new Map();
const state = {
  account: null,
  savedAccount: null,
  savedAccounts: [],
  unifiedInbox: readPreference("goshawk-unified-inbox", "false") === "true",
  defaultAccountId: null,
  googleOauthConfigured: false,
  googleServicesAvailable: false,
  googleServicesStatus: null,
  online: false,
  syncStatus: null,
  backgroundPreferences: null,
  offlineQueue: {pending: 0, blocked: 0, error: null},
  folder: "inbox",
  focus: "general",
  threads: [],
  sortOrder: readPreference("goshawk-mail-sort", "newest"),
  history: {folder: null, available: false, loading: false, error: false},
  remoteSearch: null,
  categories: [],
  gmailLabelId: null,
  gmailLabelName: "",
  gmailLabelEditing: null,
  contacts: [],
  contactEditorId: null,
  quickFilters:
      {unread: false, flagged: false, hasAttachments: false, today: false, categoryId: null},
  currentConversation: null,
  composer: null,
  selectedId: null,
  checkedThreads: new Set(),
  checkAnchor: null,
  bulkBusy: false,
  bulkOperationId: null,
  query: "",
  view: "mail",
  calendarMode: "week",
  calendarCursor: new Date(),
  events: [],
  selectedEvent: null,
  searchTimer: null,
  themePreference: "light",
  density: "comfortable",
};

const systemDark = window.matchMedia ? window.matchMedia("(prefers-color-scheme: dark)") : null;

const folderNames = {
  inbox: "Odebrane",
  drafts: "Wersje robocze",
  sent: "Wysłane",
  archive: "Archiwum",
  junk: "Niechciane",
  deleted: "Elementy usunięte",
  snoozed: "Przypomnienia",
};

const $ = (selector, root = document) => root.querySelector(selector);
const $$ = (selector, root = document) => [...root.querySelectorAll(selector)];

function dateIso(date) {
  const y = date.getFullYear();
  const m = String(date.getMonth() + 1).padStart(2, "0");
  const d = String(date.getDate()).padStart(2, "0");
  return `${y}-${m}-${d}`;
}

function mondayOf(date) {
  const day = new Date(date.getFullYear(), date.getMonth(), date.getDate());
  const delta = (day.getDay() + 6) % 7;
  day.setDate(day.getDate() - delta);
  return day;
}

function shiftDate(date, count) {
  const next = new Date(date);
  next.setDate(next.getDate() + count);
  return next;
}

function startOfDay(date) {
  return new Date(date.getFullYear(), date.getMonth(), date.getDate());
}

// Three-pane mail client list sections. received_at is RFC 3339 (UTC or offset).
function dateGroup(value) {
  const date = new Date(value);
  if (Number.isNaN(date.getTime()))
    return "Starsze";
  const days = Math.round((startOfDay(new Date()) - startOfDay(date)) / 86400000);
  if (days <= 0)
    return "Dzisiaj";
  if (days === 1)
    return "Wczoraj";
  if (date >= mondayOf(new Date()))
    return "Wcześniej w tym tygodniu";
  if (days < 14)
    return "W zeszłym tygodniu";
  return "Starsze";
}

function shortTime(value) {
  const date = new Date(value);
  if (Number.isNaN(date.getTime()))
    return "";
  const day = new Intl.DateTimeFormat("pl-PL", {
    day: "2-digit",
    month: "2-digit",
    year: "numeric",
  }).format(date);
  const time = clockTime(value);
  return `${day} ${time}`;
}

function safeText(value = "") {
  return String(value).replace(/[&<>"']/g, (char) => ({
                                             "&": "&amp;",
                                             "<": "&lt;",
                                             ">": "&gt;",
                                             '"': "&quot;",
                                             "'": "&#39;",
                                           })[char]);
}

function safeColor(value) {
  return /^#[0-9a-f]{6}$/i.test(String(value || "")) ? value : "#7181d9";
}

// Classify a link from a mail body. Only https:, http:, mailto: and tel: are
// kept; anything else (javascript:, data:, file:, relative or malformed URLs)
// loses its href. Returns the normalised href and a display string.
function safeLinkTarget(raw) {
  const value = String(raw || "").trim();
  if (!value)
    return null;
  let url;
  try {
    url = new URL(value);
  } catch {
    return null;
  }
  const protocol = url.protocol.toLowerCase();
  if (protocol === "https:" || protocol === "http:") {
    if (!url.hostname)
      return null;
    return {kind: protocol === "https:" ? "web" : "insecure", href: url.href, display: url.href};
  }
  if (protocol === "mailto:") {
    const to = decodeURIComponent(url.pathname || "");
    if (to && !/^[^\s@<>]+@[^\s@<>]+$/.test(to.split(",")[0].trim()))
      return null;
    return {kind: "mailto", href: url.href, display: `E-mail: ${to || "(bez adresu)"}`};
  }
  if (protocol === "tel:") {
    const number = decodeURIComponent(url.pathname || "").replace(/[^0-9+*#()\- ]/g, "");
    if (!/[0-9]{3,}/.test(number.replace(/\D/g, "")))
      return null;
    return {kind: "tel", href: `tel:${number.replace(/\s+/g, "")}`, display: `Telefon: ${number}`};
  }
  return null;
}

// Render only a small formatting allowlist. Images, styles, scripts, frames,
// forms and every unapproved attribute are discarded. CSP also limits img-src
// to local/data URLs so a remote pixel cannot be fetched by the reader.
function sanitizeMailHtml(source) {
  const parsed = new DOMParser().parseFromString(String(source || ""), "text/html");
  const allowed = new Set(["P", "BR", "B", "STRONG", "I", "EM", "UL", "OL", "LI", "A"]);
  const blocked = new Set([
    "SCRIPT",
    "STYLE",
    "IFRAME",
    "OBJECT",
    "EMBED",
    "FORM",
    "SVG",
    "MATH",
    "IMG",
    "VIDEO",
    "AUDIO"
  ]);
  const copy = (node) => {
    if (node.nodeType === Node.TEXT_NODE)
      return document.createTextNode(node.nodeValue || "");
    if (node.nodeType !== Node.ELEMENT_NODE)
      return document.createDocumentFragment();
    if (blocked.has(node.tagName))
      return document.createDocumentFragment();
    if (!allowed.has(node.tagName)) {
      const fragment = document.createDocumentFragment();
      node.childNodes.forEach((child) => fragment.append(copy(child)));
      return fragment;
    }
    const element = document.createElement(node.tagName.toLowerCase());
    if (node.tagName === "A") {
      const href = node.getAttribute("href") || "";
      const safe = safeLinkTarget(href);
      if (safe) {
        element.setAttribute("href", safe.href);
        element.setAttribute("rel", "noopener noreferrer");
        element.setAttribute("title", safe.display);
      }
    }
    node.childNodes.forEach((child) => element.append(copy(child)));
    return element;
  };
  const output = document.createElement("div");
  parsed.body.childNodes.forEach((child) => output.append(copy(child)));
  return output.innerHTML;
}

// Tauri rejects with the Rust Err(String) value (a plain string), WebKit/JS
// with Error objects. Always surface a readable message.
function errorText(error) {
  if (error == null)
    return "nieznany błąd";
  if (typeof error === "string")
    return error;
  return error.message || String(error);
}

function friendlySyncError(error) {
  const details = errorText(error).toLowerCase();
  if (
    details.includes("nieznany wynik przeniesienia") ||
    details.includes("przerwano przeniesienie")
  ) {
    return "Sprawdź foldery poczty przed ponowieniem przeniesienia.";
  }
  const networkErrors = [
    "adres imap",
    "failed to lookup",
    "name resolution",
    "odwzorowanie nazwy",
    "połączenie imap",
    "connection refused",
    "timed out",
    "network is unreachable",
    "os error 101",
  ];
  if (networkErrors.some((text) => details.includes(text))) {
    return "Nie można połączyć się z pocztą. Sprawdź internet i spróbuj ponownie.";
  }
  if (
    details.includes("logowanie imap") ||
    details.includes("authentication") ||
    details.includes("invalid credentials")
  ) {
    return "Nie udało się zalogować do poczty. Sprawdź ustawienia konta.";
  }
  if (details.includes("tls") || details.includes("certificate")) {
    return "Nie udało się bezpiecznie połączyć z pocztą. Sprawdź ustawienia konta.";
  }
  if (details.includes("konflikt") || details.includes("uidvalidity")) {
    return "Stan skrzynki się zmienił. Odśwież pocztę i sprawdź kolejkę.";
  }
  if (details.includes("synchronizacja już trwa")) {
    return "Synchronizacja już trwa. Poczekaj chwilę.";
  }
  return "Nie udało się odświeżyć poczty. Spróbuj ponownie za chwilę.";
}

async function call(command, args) {
  if (!invoke)
    throw new Error("To okno wymaga uruchomienia przez Tauri.");
  return invoke(command, args);
}

// Wrap async UI handlers so a rejected invoke never becomes a silent
// unhandled rejection.
function guarded(handler, label = "Operacja nie powiodła się") {
  return async (...args) => {
    try {
      return await handler(...args);
    } catch (error) {
      console.error(error);
      toast(`${label}: ${errorText(error)}`, "error");
    }
  };
}

window.addEventListener("unhandledrejection", (event) => {
  console.error(event.reason);
  toast(`Nieoczekiwany błąd: ${errorText(event.reason)}`, "error");
});

function showMoveUndo(message, operation) {
  const region = $("#toast-region");
  const notice = document.createElement("div");
  notice.className = "toast success undo-toast";
  notice.setAttribute("role", "status");
  const text = document.createElement("span");
  text.textContent = message;
  const undo = document.createElement("button");
  undo.type = "button";
  undo.textContent = "Cofnij";
  notice.append(text, undo);
  region.append(notice);
  const timeout = window.setTimeout(() => notice.remove(), 7500);
  undo.addEventListener("click", guarded(async () => {
    undo.disabled = true;
    try {
      await call("undo_thread_move", {operation});
      window.clearTimeout(timeout);
      notice.remove();
      toast("Cofnięto przeniesienie");
      await syncFolderCounts();
      await loadThreads();
    } finally {
      undo.disabled = false;
    }
  }, "Nie udało się cofnąć operacji"));
}

let reminderThreadId = null;

function localDateTimeValue(date) {
  const pad = (value) => String(value).padStart(2, "0");
  return `${date.getFullYear()}-${pad(date.getMonth() + 1)}-${pad(date.getDate())}T${pad(date.getHours())}:${pad(date.getMinutes())}`;
}

function reminderPreset(preset) {
  const date = new Date();
  if (preset === "hour") {
    date.setHours(date.getHours() + 1);
  } else {
    const days = preset === "monday" ? ((8 - date.getDay()) % 7 || 7) : 1;
    date.setDate(date.getDate() + days);
    date.setHours(9, 0, 0, 0);
  }
  return date;
}

function openReminder(id) {
  reminderThreadId = id;
  $("#reminder-date").min = localDateTimeValue(new Date());
  $("#reminder-date").value = localDateTimeValue(reminderPreset("tomorrow"));
  $("#reminder-scrim").classList.remove("hidden");
  $("#reminder-date").focus();
}

function toast(message, type = "success") {
  const region = $("#toast-region");
  if (!region)
    return;
  while (region.children.length >= 4) region.firstElementChild.remove();
  const node = document.createElement("div");
  node.className = `toast ${type}`;
  node.textContent = message;
  node.setAttribute("role", type === "error" ? "alert" : "status");
  region.append(node);
  window.setTimeout(() => node.remove(), type === "error" ? 6000 : 3400);
}

function readPreference(key, fallback) {
  try {
    return localStorage.getItem(key) || fallback;
  } catch {
    return fallback;
  }
}

function writePreference(key, value) {
  try {
    localStorage.setItem(key, value);
  } catch { /* Preferences are best-effort. */
  }
}

function rememberView() {
  const folder = state.folder === "gmail-labels" ? "inbox" : state.folder;
  writePreference("goshawk-last-view", JSON.stringify({view: state.view, folder}));
}

function restoreView() {
  try {
    const saved = JSON.parse(readPreference("goshawk-last-view", "{}"));
    const folders = ["inbox", "drafts", "sent", "archive", "junk", "deleted"];
    const views = ["mail", "calendar", "contacts", "settings"];
    if (folders.includes(saved.folder)) {
      state.folder = saved.folder;
      $$(".folder-link").forEach((button) => {
        button.classList.toggle("active", button.dataset.folder === state.folder);
      });
    }
    if (views.includes(saved.view)) setView(saved.view);
  } catch {
    // Niepoprawny zapis pozostawia domyślny widok.
  }
}

// preference: "light" | "dark" | "system". "system" follows the desktop
// colour scheme reported by WebKitGTK through prefers-color-scheme.
function setTheme(preference) {
  state.themePreference = ["light", "dark", "system"].includes(preference) ? preference : "light";
  let effective = state.themePreference;
  if (state.themePreference === "system")
    effective = systemDark?.matches ? "dark" : "light";
  document.documentElement.dataset.theme = effective;
  document.documentElement.dataset.themePreference = state.themePreference;
  writePreference("goshawk-theme", state.themePreference);
}

function setDensity(density) {
  state.density = density === "compact" ? "compact" : "comfortable";
  document.documentElement.dataset.density = state.density;
  writePreference("goshawk-density", state.density);
}

function accountInitials(account) {
  const name = String(account?.name || "").trim();
  const email = String(account?.email || "").trim();
  const localPart = email.split("@")[0].split("+")[0];
  const parts = name.includes(" ")
    ? name.split(/\s+/)
    : localPart.split(/[._-]+/);
  const words = parts.filter(Boolean);
  if (!words.length) return "?";

  const first = Array.from(words[0])[0];
  const last = words.length > 1 ? Array.from(words[words.length - 1])[0] : "";
  return (first + last).toLocaleUpperCase("pl-PL");
}

function applyAccount(data) {
  if (state.account?.id !== data.account?.id) {
    state.remoteSearch = null;
    state.googleServicesStatus = null;
    clearThreadChecks();
    conversationCache.clear();
    state.threadRequest = (state.threadRequest || 0) + 1;
    state.listRequest = (state.listRequest || 0) + 1;
    state.currentConversation = null;
  }
  state.account = data.account;
  state.savedAccount = data.saved_account || null;
  state.savedAccounts = data.saved_accounts || (state.savedAccount ? [state.savedAccount] : []);
  state.defaultAccountId = data.default_account_id || state.savedAccounts[0]?.id || null;
  state.googleOauthConfigured = Boolean(data.google_oauth_configured);
  state.googleServicesAvailable = Boolean(data.google_services_available);
  state.online = Boolean(data.online);
  $("#search-all").classList.toggle("hidden", !state.online);
  state.ownEmail = String(data.account?.email || "").toLowerCase();
  $(".account-label strong").textContent = data.account.name;
  $(".account-label small").textContent = data.account.email;
  const initials = accountInitials(data.account);
  $(".account-avatar").textContent = initials;
  $(".profile-avatar").textContent = initials;
  $("#profile-button").setAttribute("aria-label", `Konto ${data.account.email}`);
  $(".account-status").textContent = state.online ? "IMAP / SMTP" : "Brak połączonego konta";
}

function showAccountFields(visible) {
  const fields = $("#account-fields");
  fields.classList.toggle("hidden", !visible);
  $$("input, select, button", fields).forEach((field) => {
    field.disabled = !visible;
  });
  $("#configure-account").classList.toggle("hidden", !visible);
  if (visible) updateGoogleFields();
}

let profileSwitching = false;

function closeProfileMenu(returnFocus = false) {
  const menu = $("#profile-menu");
  menu.classList.add("hidden");
  $("#profile-button").setAttribute("aria-expanded", "false");
  if (returnFocus) $("#profile-button").focus();
}

function openHelp() {
  closeProfileMenu();
  $("#help-query").value = "";
  $$(".help-topic").forEach((topic, index) => {
    topic.open = index === 0;
  });
  filterHelpTopics();
  $("#help-scrim").classList.remove("hidden");
  $("#help-query").focus();
  call("get_build_identifier").then((identifier) => {
    $("#help-build-identifier").textContent = `Goshawk build: ${identifier}`;
  }).catch(() => {
    $("#help-build-identifier").textContent = "Goshawk build: niedostępny";
  });
}

function closeHelp(returnFocus = true) {
  $("#help-scrim").classList.add("hidden");
  if (returnFocus) $(".help-button").focus();
}

function normalizeHelpText(value) {
  return value.toLocaleLowerCase("pl-PL")
    .normalize("NFD")
    .replace(/[\u0300-\u036f]/g, "")
    .replace(/ł/g, "l");
}

function filterHelpTopics() {
  const query = normalizeHelpText($("#help-query").value.trim());
  const words = query.split(/\s+/).filter(Boolean);
  let matches = 0;
  $$(".help-topic").forEach((topic) => {
    const text = normalizeHelpText(topic.textContent);
    const visible = words.every((word) => text.includes(word));
    topic.classList.toggle("hidden", !visible);
    if (visible) matches++;
    if (query && visible) topic.open = true;
  });
  $("#help-no-results").classList.toggle("hidden", matches > 0);
}

function bindHelp() {
  $(".help-button").addEventListener("click", openHelp);
  $("#help-close").addEventListener("click", () => closeHelp());
  $("#help-query").addEventListener("input", filterHelpTopics);
  $("#help-scrim").addEventListener("click", (event) => {
    if (event.target === $("#help-scrim")) closeHelp();
  });
  $$("[data-help-action]").forEach((button) => {
    button.addEventListener("click", () => {
      closeHelp(false);
      if (button.dataset.helpAction === "accounts") {
        showAccountDialog();
        ($("#close-account").classList.contains("hidden")
          ? $("#account-email") : $("#close-account")).focus();
      } else if (button.dataset.helpAction === "settings") {
        setView("settings");
        $('[data-view="settings"]').focus();
      }
    });
  });
  $("#help-scrim").addEventListener("keydown", (event) => {
    if (event.key !== "Tab") return;
    const focusable = $$("button, input, summary", $("#help-scrim"))
      .filter((element) => element.getClientRects().length > 0 && !element.disabled);
    const first = focusable[0];
    const last = focusable[focusable.length - 1];
    if (event.shiftKey && document.activeElement === first) {
      event.preventDefault();
      last.focus();
    } else if (!event.shiftKey && document.activeElement === last) {
      event.preventDefault();
      first.focus();
    }
  });
}

function renderProfileMenu() {
  const list = $("#profile-menu-list");
  list.replaceChildren();
  $("#profile-add-account").disabled = profileSwitching;
  $("#profile-manage-accounts").disabled = profileSwitching;
  for (const account of state.savedAccounts) {
    const active = state.online && state.account?.id === account.id;
    const button = document.createElement("button");
    button.type = "button";
    button.className = "profile-account-option";
    button.classList.toggle("active", active);
    button.disabled = profileSwitching;
    if (active) button.setAttribute("aria-current", "true");

    const avatar = document.createElement("span");
    avatar.className = "profile-account-avatar";
    avatar.textContent = accountInitials(account);
    const copy = document.createElement("span");
    copy.className = "profile-account-copy";
    const email = document.createElement("strong");
    email.textContent = account.email;
    copy.append(email);
    if (active) {
      const label = document.createElement("small");
      label.textContent = "Aktywne konto";
      copy.append(label);
    }
    button.append(avatar, copy);
    button.addEventListener("click", async () => {
      if (active) {
        closeProfileMenu(true);
        return;
      }
      if (profileSwitching) return;
      profileSwitching = true;
      renderProfileMenu();
      $("#profile-menu-status").textContent = "Przełączanie konta…";
      try {
        await call("switch_account", {online: true, accountId: account.id});
        await refreshAccount();
        closeProfileMenu(true);
      } catch (error) {
        $("#profile-menu-status").textContent = `Nie udało się przełączyć konta: ${errorText(error)}`;
      } finally {
        profileSwitching = false;
        if (!$("#profile-menu").classList.contains("hidden")) renderProfileMenu();
      }
    });
    list.append(button);
  }
  if (!state.savedAccounts.length) {
    const empty = document.createElement("p");
    empty.className = "profile-menu-empty";
    empty.textContent = "Brak zapisanych kont.";
    list.append(empty);
  }
}

function toggleProfileMenu() {
  const menu = $("#profile-menu");
  if (!menu.classList.contains("hidden")) {
    closeProfileMenu(true);
    return;
  }
  $("#profile-menu-status").textContent = profileSwitching ? "Przełączanie konta…" : "";
  renderProfileMenu();
  menu.classList.remove("hidden");
  $("#profile-button").setAttribute("aria-expanded", "true");
  const first = $(".profile-account-option.active", menu) || $(".profile-account-option", menu);
  (first || $("#profile-add-account")).focus();
}

function showAccountDialog() {
  closeProfileMenu();
  const options = $("#account-options");
  options.innerHTML = "";
  $("#account-result").textContent = "";

  async function selectAccount(online, accountId) {
    await call("switch_account", {online, accountId});
    await refreshAccount();
    closeAccountDialog();
  }

  for (const account of state.savedAccounts) {
    const row = document.createElement("div");
    row.className = "account-option-row";
    const info = document.createElement("div");
    info.className = "account-option-info";
    const label = document.createElement("strong");
    label.textContent = account.email;
    const status = document.createElement("small");
    const active = state.online && state.account?.id === account.id;
    const sync = state.syncStatus;
    const error = String(active ? sync?.error || "" : "").toLowerCase();
    const lastSuccess = sync?.accountLastSuccess?.[account.id] ||
      (active ? sync?.lastSuccess : null);
    let statusLabel = active ? "Aktywne konto" : "Zapisane konto";
    if (active && sync?.phase === "syncing") statusLabel = "Synchronizacja…";
    else if (active && /logowanie imap|authentication|credentials/.test(error)) {
      statusLabel = "Wymaga logowania";
    } else if (active && /adres imap|połączenie imap|lookup|timed out/.test(error)) {
      statusLabel = "Brak połączenia";
    } else if (active && lastSuccess && !error) statusLabel = "Połączono";
    status.textContent = statusLabel + (lastSuccess
      ? ` · Ostatnio ${new Date(lastSuccess).toLocaleString("pl-PL")}`
      : "");
    info.append(label, status);
    if (account.id === state.defaultAccountId) {
      const defaultLabel = document.createElement("small");
      defaultLabel.textContent = "Konto domyślne";
      info.append(defaultLabel);
    }
    const button = document.createElement("button");
    button.type = "button";
    button.className = "text-button";
    const selected = state.online && state.account?.id === account.id;
    button.textContent = selected ? "Aktywne" : "Otwórz konto";
    button.disabled = selected;
    button.addEventListener("click", guarded(
      () => selectAccount(true, account.id),
      "Nie udało się przełączyć konta"
    ));
    const actions = document.createElement("div");
    actions.className = "account-option-actions";
    actions.append(button);
    if (account.id !== state.defaultAccountId) {
      const makeDefault = document.createElement("button");
      makeDefault.type = "button";
      makeDefault.className = "text-button";
      makeDefault.textContent = "Ustaw jako domyślne";
      makeDefault.addEventListener("click", async () => {
        makeDefault.disabled = true;
        try {
          await call("set_default_account", {id: account.id});
          state.defaultAccountId = account.id;
          showAccountDialog();
          toast("Zmieniono konto domyślne.");
        } catch (error) {
          $("#account-result").textContent = errorText(error);
          makeDefault.disabled = false;
        }
      });
      actions.append(makeDefault);
    }
    const check = document.createElement("button");
    check.type = "button";
    check.className = "text-button";
    check.textContent = "Sprawdź połączenie";
    check.addEventListener("click", async () => {
      check.disabled = true;
      status.textContent = "Sprawdzanie połączenia…";
      try {
        const result = await call("check_account_connection", {id: account.id});
        status.textContent = `Odbieranie: ${result.imap ? "działa" : "brak połączenia"} · ` +
          `Wysyłanie: ${result.smtp ? "działa" : "brak połączenia"}`;
      } catch {
        status.textContent = "Sprawdź logowanie do konta i spróbuj ponownie.";
      } finally {
        check.disabled = false;
      }
    });
    actions.append(check);
    if (isGmailAddress(account.email)) {
      const reconnect = document.createElement("button");
      reconnect.type = "button";
      reconnect.className = "text-button";
      reconnect.textContent = "Połącz przez Google";
      reconnect.addEventListener("click", () => {
        if (state.accountBusy) return;
        clearAccountFields();
        showAccountFields(true);
        $("#account-email").value = account.email;
        updateGoogleFields();
        updateGoogleLoginHint();
        $("#google-login").focus();
      });
      actions.append(reconnect);
    } else {
      const reconnect = document.createElement("button");
      reconnect.type = "button";
      reconnect.className = "text-button";
      reconnect.textContent = "Połącz ponownie";
      reconnect.addEventListener("click", () => {
        clearAccountFields();
        reconnectAccountId = account.id;
        $("#account-email").value = account.email;
        $("#account-email").readOnly = true;
        $("#account-imap-host").value = account.imapHost;
        $("#account-imap-port").value = account.imapPort;
        $("#account-smtp-host").value = account.smtpHost;
        $("#account-smtp-port").value = account.smtpPort;
        $("#account-smtp-security").value = account.smtpStarttls ? "starttls" : "tls";
        showAccountFields(true);
        $("#account-password").focus();
      });
      actions.append(reconnect);
    }
    for (const [command, title, prompt] of [
      ["clear_account_cache", "Wyczyść cache",
       "Usunąć lokalną kopię wraz z priorytetami, kategoriami i przypomnieniami? Poczta na serwerze pozostanie."],
      ["remove_account", "Usuń konto", "Usunąć konto i jego lokalne dane z Goshawk?"],
    ]) {
      const action = document.createElement("button");
      action.type = "button";
      action.className = "text-button";
      action.textContent = title;
      action.addEventListener("click", async () => {
        if (action.dataset.confirm !== "yes") {
          action.dataset.confirm = "yes";
          action.textContent = "Potwierdź";
          $("#account-result").textContent = prompt;
          return;
        }
        action.disabled = true;
        try {
          const result = await call(command, {id: account.id});
          await refreshAccount();
          showAccountDialog();
          toast(result?.warnings?.length
            ? `Konto usunięte. Część danych wymaga ręcznego sprzątania: ${result.warnings.join(" ")}`
            : command === "remove_account" ? "Konto usunięte" : "Lokalny cache wyczyszczony");
        } catch (error) {
          $("#account-result").textContent = errorText(error);
          action.disabled = false;
          action.dataset.confirm = "";
          action.textContent = title;
        }
      });
      actions.append(action);
    }
    row.append(info, actions);
    options.append(row);
  }

  if (state.savedAccounts.length) {
    const add = document.createElement("button");
    add.type = "button";
    add.className = "primary-button";
    add.textContent = "Dodaj kolejne konto";
    add.addEventListener("click", () => {
      clearAccountFields();
      showAccountFields(true);
      $("#account-email").focus();
    });
    options.append(add);
  }

  clearAccountFields();
  showAccountFields(state.savedAccounts.length === 0);
  $("#close-account").classList.toggle("hidden", !state.online);
  $("#account-title").textContent = state.online ? "Konta pocztowe" : "Połącz konto pocztowe";
  $("#account-scrim").classList.remove("hidden");
}

let reconnectAccountId = null;

function clearAccountFields() {
  $("#account-form").reset();
  $("#account-email").readOnly = false;
  reconnectAccountId = null;
  discoveredAccountEmail = null;
  googleManual = false;
  $("#google-oauth").classList.add("hidden");
  $("#account-result").textContent = "";
}

function closeAccountDialog() {
  if (state.accountBusy || !state.online) return;
  $("#account-password").value = "";
  $("#account-scrim").classList.add("hidden");
}

let googleSyncInFlight = null;
let lastGoogleSync = {accountId: null, time: 0};

let gmailLabelSync = null;
let lastGmailLabelSync = {accountId: null, time: 0};

function renderLocalCategories() {
  const list = $("#local-category-list");
  list.replaceChildren();
  for (const category of state.categories.filter((item) => item.id.startsWith("local-cat:"))) {
    const row = document.createElement("div");
    row.className = "local-category-row";
    const select = document.createElement("button");
    select.type = "button";
    select.className = "local-category-select";
    const selected = state.folder === "all-mail" &&
      state.quickFilters.categoryId === category.id;
    select.classList.toggle("active", selected);
    select.setAttribute("aria-pressed", String(selected));
    const dot = document.createElement("i");
    dot.className = "gmail-label-dot";
    dot.style.backgroundColor = safeColor(category.color);
    const name = document.createElement("span");
    name.textContent = category.name;
    select.append(dot, name);
    select.addEventListener("click", guarded(async () => {
      state.remoteSearch = null;
      state.folder = "all-mail";
      state.query = "";
      $("#search-input").value = "";
      state.quickFilters = {
        unread: false, flagged: false, hasAttachments: false, today: false,
        categoryId: category.id,
      };
      state.selectedId = null;
      clearThreadChecks();
      $$(".folder-link").forEach((button) => button.classList.remove("active"));
      setView("mail");
      await loadThreads(false);
    }, "Nie udało się otworzyć kategorii"));
    const edit = document.createElement("button");
    edit.type = "button";
    edit.className = "text-button local-category-edit";
    edit.textContent = "Edytuj";
    edit.setAttribute("aria-label", `Edytuj kategorię: ${category.name}`);
    edit.addEventListener("click", () => openLocalCategoryEditor(category));
    row.append(select, edit);
    list.append(row);
  }
}

let editingLocalCategory = null;
let confirmCategoryDelete = false;

function openLocalCategoryEditor(category = null) {
  editingLocalCategory = category?.id || null;
  confirmCategoryDelete = false;
  $("#local-category-title").textContent = category ? "Edytuj kategorię" : "Nowa kategoria lokalna";
  $("#local-category-name").value = category?.name || "";
  $("#local-category-color").value = safeColor(category?.color || "#3974dc");
  $("#local-category-delete").classList.toggle("hidden", !category);
  $("#local-category-delete").textContent = "Usuń kategorię";
  $("#local-category-scrim").classList.remove("hidden");
  $("#local-category-name").focus();
}

async function refreshLocalCategories() {
  state.categories = await call("list_categories");
  conversationCache.clear();
  state.readerVersion = null;
  renderLocalCategories();
  renderQuickFilters();
  $("#local-category-scrim").classList.add("hidden");
  await loadThreads();
}

function renderGmailLabels() {
  renderLocalCategories();
  const section = $("#gmail-label-section");
  section.classList.toggle("hidden", !state.googleServicesAvailable);
  const list = $("#gmail-label-list");
  list.replaceChildren();
  $("#gmail-label-rename").classList.toggle("hidden", !state.gmailLabelId);
  if (!state.googleServicesAvailable) return;

  const labels = state.categories.filter((category) => category.id.startsWith("gmail-label:"));
  for (const label of labels) {
    const button = document.createElement("button");
    button.type = "button";
    button.className = "folder-link gmail-label-link";
    button.classList.toggle("active", state.gmailLabelId === label.id);
    const dot = document.createElement("i");
    dot.className = "gmail-label-dot";
    dot.style.backgroundColor = safeColor(label.color);
    const name = document.createElement("span");
    name.textContent = label.name;
    button.append(dot, name);
    button.addEventListener("click", guarded(async () => {
      clearThreadChecks();
      if (state.folder === "all-mail") state.quickFilters.categoryId = null;
      state.gmailLabelId = label.id;
      state.gmailLabelName = label.name;
      state.folder = "gmail-labels";
      state.selectedId = null;
      state.query = "";
      $("#search-input").value = "";
      $$(".folder-link").forEach((item) => item.classList.remove("active"));
      renderGmailLabels();
      setView("mail");
      $("#gmail-label-status").textContent = "Pobieranie wiadomości etykiety…";
      try {
        const remaining = await call("load_gmail_label", {categoryId: label.id});
        if (state.gmailLabelId === label.id) {
          $("#gmail-label-more").classList.toggle("hidden", !remaining);
          await loadThreads(false);
        }
      } finally {
        $("#gmail-label-status").textContent = "";
      }
    }, "Nie udało się otworzyć etykiety"));
    list.append(button);
  }
}

async function syncGmailLabels(force = false) {
  if (!state.googleServicesAvailable) return;
  const accountId = state.account?.id;
  if (gmailLabelSync) {
    await gmailLabelSync;
    if (state.account?.id !== accountId) return;
    if (!force && lastGmailLabelSync.accountId === accountId) return;
  }
  if (!force && lastGmailLabelSync.accountId === accountId &&
      Date.now() - lastGmailLabelSync.time < 120000) return;

  gmailLabelSync = (async () => {
    try {
      await call("sync_gmail_labels");
      if (state.account?.id !== accountId) return;
      state.categories = await call("list_categories");
      const selectedLabel = state.categories.find((label) => label.id === state.gmailLabelId);
      if (selectedLabel) state.gmailLabelName = selectedLabel.name;
      lastGmailLabelSync = {accountId, time: Date.now()};
      renderGmailLabels();
      $("#gmail-label-status").textContent = "";
      $("#gmail-label-retry").classList.add("hidden");
      if (state.view === "mail") await loadThreads();
    } catch (error) {
      if (state.account?.id !== accountId) return;
      $("#gmail-label-status").textContent = errorText(error);
      $("#gmail-label-retry").classList.remove("hidden");
    }
  })();
  try {
    await gmailLabelSync;
  } finally {
    gmailLabelSync = null;
  }
}

function openGmailLabelEditor(id = null) {
  state.gmailLabelEditing = id;
  const label = state.categories.find((category) => category.id === id);
  $("#gmail-label-title").textContent = label ? "Zmień nazwę etykiety" : "Nowa etykieta";
  $("#gmail-label-name").value = label?.name || "";
  $("#gmail-label-scrim").classList.remove("hidden");
  $("#gmail-label-name").focus();
}

async function syncGoogleServices(force = false) {
  if (!state.googleServicesAvailable) return;
  const accountId = state.account?.id;
  if (googleSyncInFlight) {
    await googleSyncInFlight;
    if (state.account?.id !== accountId || !state.googleServicesAvailable) return;
    if (lastGoogleSync.accountId === accountId) return;
  }
  if (!force && lastGoogleSync.accountId === accountId &&
      Date.now() - lastGoogleSync.time < 15 * 60 * 1000) return;

  googleSyncInFlight = (async () => {
    let status;
    try {
      status = await call("sync_google_services");
    } catch (error) {
      status = {calendarError: errorText(error), contactsError: errorText(error)};
    }
    if (state.account?.id !== accountId || !state.googleServicesAvailable) return;
    state.googleServicesStatus = status;
    lastGoogleSync = {accountId, time: Date.now()};
    await refreshContacts();
    if (state.view === "contacts") renderContacts();
    if (state.view === "calendar") await renderCalendar();
  })().catch((error) => console.warn("Synchronizacja usług Google:", error));
  try {
    await googleSyncInFlight;
  } finally {
    googleSyncInFlight = null;
  }
}

function googleServiceNotice(service) {
  const notice = document.createElement("div");
  notice.className = "google-service-notice";
  const error = state.googleServicesStatus?.[service + "Error"];
  const text = document.createElement("span");
  text.textContent = error || "Dane Google są synchronizowane z aktywnym kontem.";
  const retry = document.createElement("button");
  retry.type = "button";
  retry.className = "text-button";
  retry.textContent = "Odśwież dane Google";
  retry.addEventListener("click", () => syncGoogleServices(true));
  const reconnect = document.createElement("button");
  reconnect.type = "button";
  reconnect.className = "text-button";
  reconnect.textContent = "Odnów zgodę Google";
  reconnect.addEventListener("click", showAccountDialog);
  notice.append(text, retry, reconnect);
  return notice;
}

async function refreshAccount() {
  const data = await call("bootstrap");
  applyAccount(data);
  applySyncStatus(await call("get_sync_status"));
  await refreshOfflineQueue();
  state.events = data.events;
  state.categories = data.categories || [];
  state.gmailLabelId = null;
  state.gmailLabelName = "";
  $("#gmail-label-more").classList.add("hidden");
  renderGmailLabels();
  state.folder = "inbox";
  state.focus = "general";
  state.query = "";
  $("#search-input").value = "";
  syncCounts(data.folders);
  setView("mail");
  await loadThreads(false);
  await refreshContacts().catch(console.warn);
  syncGoogleServices(true);
  syncGmailLabels(true);
}

async function openRequestedMessage() {
  const message = await call("take_open_message");
  if (!message) return;
  if (state.account?.id !== message.accountId) {
    await call("switch_account", {online: true, accountId: message.accountId});
  }
  await refreshAccount();
  await selectThread(message.threadId);
}

function isGmailAddress(email) {
  return /@(gmail\.com|googlemail\.com)$/i.test(String(email).trim());
}

let googleManual = false;

function updateGoogleFields() {
  const gmail = isGmailAddress($("#account-email").value);
  const useGoogle = gmail && !googleManual;
  $("#google-oauth").classList.toggle("hidden", !useGoogle);
  $("#google-back").classList.toggle("hidden", !(gmail && googleManual));
  const manual = $("#account-manual-fields");
  manual.classList.toggle("hidden", useGoogle);
  $$("input, select", manual).forEach((field) => {
    field.disabled = useGoogle;
  });
  $("#configure-account").classList.toggle("hidden", useGoogle);
  updateGoogleLoginHint();
}

function updateGoogleLoginHint() {
  $("#google-oauth-hint").textContent = state.googleOauthConfigured
    ? "Google otworzy bezpieczne okno zgody."
    : "To wydanie nie ma skonfigurowanego klienta OAuth Google. Zobacz README.";
}

async function loginWithGoogle() {
  const email = $("#account-email");
  if (!email.reportValidity() || !isGmailAddress(email.value)) return;
  if (!state.googleOauthConfigured) {
    $("#account-result").textContent =
      "Brak konfiguracji OAuth w wydaniu Goshawk. Skonfiguruj klienta zgodnie z README.";
    return;
  }
  if (state.accountBusy) return;
  state.accountBusy = true;
  const button = $("#google-login");
  button.disabled = true;
  $("#account-result").textContent = "Dokończ logowanie w przeglądarce Google…";
  try {
    await call("authorize_google", {email: email.value.trim()});
    await refreshAccount();
    state.accountBusy = false;
    clearAccountFields();
    closeAccountDialog();
    toast("Konto Google połączone. Pobieranie poczty trwa w tle.");
  } catch (error) {
    $("#account-result").textContent = errorText(error);
  } finally {
    state.accountBusy = false;
    button.disabled = false;
  }
}

let discoveredAccountEmail = null;

async function discoverAccount() {
  const email = $("#account-email");
  if (!email.reportValidity()) return;

  const address = email.value.trim();
  const button = $("#discover-account");
  button.disabled = true;
  $("#account-result").textContent = "Wyszukiwanie ustawień serwerów…";

  try {
    const settings = await call("discover_account", {email: address});
    if (email.value.trim() !== address) return;

    discoveredAccountEmail = address;
    $("#account-imap-host").value = settings.imapHost;
    $("#account-imap-port").value = settings.imapPort;
    $("#account-smtp-host").value = settings.smtpHost;
    $("#account-smtp-port").value = settings.smtpPort;
    $("#account-smtp-security").value = settings.smtpStarttls ? "starttls" : "tls";
    $("#account-result").textContent =
      `Źródło: ${settings.source}. Sprawdź ustawienia i wpisz hasło aplikacji.`;
  } catch (error) {
    $("#account-result").textContent = errorText(error);
  } finally {
    button.disabled = false;
  }
}

async function configureAccount(event) {
  event.preventDefault();
  const button = $("#configure-account");
  state.accountBusy = true;
  button.disabled = true;
  $("#account-result").textContent = "Sprawdzanie połączenia i pobieranie poczty…";
  const config = {
    id: "",
    email: $("#account-email").value.trim(),
    imapHost: $("#account-imap-host").value.trim(),
    imapPort: Number($("#account-imap-port").value),
    smtpHost: $("#account-smtp-host").value.trim(),
    smtpPort: Number($("#account-smtp-port").value),
    smtpStarttls: $("#account-smtp-security").value === "starttls",
  };
  try {
    await call("configure_account", {
      config,
      password: $("#account-password").value,
      accountId: reconnectAccountId,
    });
    await refreshAccount();
    state.accountBusy = false;
    closeAccountDialog();
    $("#account-form").reset();
    toast("Konto skonfigurowane i zsynchronizowane");
  } catch (error) {
    $("#account-result").textContent = errorText(error);
  } finally {
    state.accountBusy = false;
    button.disabled = false;
  }
}

function syncCounts(folders = []) {
  folders.forEach(({id, unread}) => {
    const badge = $(`[data-count="${id}"]`);
    if (!badge)
      return;
    badge.textContent = unread;
    badge.classList.toggle("muted", unread === 0);
    badge.classList.toggle("hidden", unread === 0 && id === "inbox");
  });
}

let offlineQueueRequest = 0;
let discardOfflineConfirmed = false;

async function refreshOfflineQueue() {
  const request = ++offlineQueueRequest;
  try {
    const status = await call("offline_queue_status");
    if (request !== offlineQueueRequest) return;
    const previousIds = JSON.stringify(state.offlineQueue.threadIds || []);
    state.offlineQueue = status;
    const currentIds = JSON.stringify(status.threadIds || []);
    if (previousIds !== currentIds) renderThreads();
    const button = $("#offline-queue-button");
    const count = status.pending + status.blocked;
    button.classList.toggle("hidden", count === 0);
    button.textContent = status.blocked
      ? `Kolejka · konflikty: ${status.blocked}`
      : `Oczekuje: ${status.pending}`;
    button.title = status.error ? friendlySyncError(status.error) : "Stan operacji offline";
    $("#offline-queue-description").textContent =
      `Oczekujące operacje: ${status.pending}. Konflikty: ${status.blocked}.` +
      (status.error ? ` ${friendlySyncError(status.error)}` : "");
    $("#offline-queue-discard").classList.toggle("hidden", status.blocked === 0);
    if (!count) $("#offline-queue-scrim").classList.add("hidden");
  } catch (error) {
    console.warn("Stan kolejki offline:", error);
  }
}

let lastSyncNotice = null;

function applySyncStatus(status) {
  state.syncStatus = status;
  if (status.phase === "error" && status.error) {
    const notice = friendlySyncError(status.error);
    if (notice !== lastSyncNotice) {
      toast(notice, "error");
      lastSyncNotice = notice;
    }
  } else if (status.phase === "idle" || status.phase === "inactive") {
    lastSyncNotice = null;
  }
  const label = $("#sync-label");
  const button = $("#sync-button");
  const syncing = status.phase === "syncing";
  button.disabled = syncing;

  let description = "Brak połączonego konta";
  if (status.phase === "error") {
    description = status.retrySeconds
      ? `Błąd synchronizacji · ponowienie za ${status.retrySeconds} s`
      : "Błąd synchronizacji";
  } else if (syncing) {
    description = "Synchronizacja…";
  } else if (status.accountId) {
    if (!status.preferences.enabled) {
      description = "Synchronizacja ręczna";
    } else if (status.pushState === "active") {
      description = "Połączenie na żywo · IDLE";
    } else if (status.pushState === "connecting") {
      description = "Łączenie IDLE…";
    } else {
      description = "Synchronizacja okresowa";
    }
  }

  label.innerHTML = '<i class="status-dot"></i>';
  label.append(document.createTextNode(` ${description}`));
  label.title = (status.error && friendlySyncError(status.error)) || (
    status.lastSuccess
      ? `Ostatnia synchronizacja: ${new Date(status.lastSuccess).toLocaleString("pl-PL")}`
      : description
  );
  const lastSync = $("#last-sync-value");
  if (lastSync) {
    lastSync.textContent = status.lastSuccess
      ? new Date(status.lastSuccess).toLocaleString("pl-PL")
      : "Brak";
  }
  const diagnostics = $("#sync-diagnostics");
  if (diagnostics) {
    diagnostics.hidden = !status.error;
    $("#sync-diagnostics-text").textContent = status.error || "";
  }
  const liveStatus = $("#live-connection-status");
  if (liveStatus) liveStatus.textContent = liveConnectionLabel(status.pushState);
}

function liveConnectionLabel(stateName) {
  return ({
    active: "Połączono na żywo",
    connecting: "Łączenie…",
    disconnected: "Rozłączono",
    unsupported: "Odświeżanie okresowe",
    disabled: "Wyłączone",
  })[stateName] || "Odświeżanie okresowe";
}

let cacheRefreshTimer = null;
let progressFrame = null;
let pendingProgress = null;
let mailViewDirty = false;

function scheduleInboxRefresh(accountId) {
  if (cacheRefreshTimer || state.view !== "mail" || state.folder !== "inbox") return;
  cacheRefreshTimer = window.setTimeout(async () => {
    cacheRefreshTimer = null;
    if (state.account?.id !== accountId || state.view !== "mail" || state.folder !== "inbox") {
      return;
    }
    try {
      await syncFolderCounts();
      await loadThreads();
    } catch (error) {
      console.warn("Odświeżanie częściowej synchronizacji:", error);
    }
  }, 800);
}

async function bindSyncEvents() {
  const listen = window.__TAURI__?.event?.listen;
  if (listen) {
    try {
      await listen("mail-sync-status", ({payload}) => applySyncStatus(payload));
      await listen("open-message-requested", () => {
        openRequestedMessage().catch((error) => toast(errorText(error), "error"));
      });
      await listen("offline-queue-changed", () => refreshOfflineQueue());
      await listen("mail-reminders-due", async ({payload}) => {
        if (payload.includes(state.account?.id) && state.view === "mail" &&
            ["inbox", "snoozed"].includes(state.folder)) {
          await loadThreads();
        }
      });
      await listen("mail-sync-progress", ({payload}) => {
        const [accountId, folder, index, folders, completed, total] = payload;
        if (state.account?.id !== accountId || state.syncStatus?.phase !== "syncing") {
          return;
        }
        if (folder === "inbox" && completed > 0) scheduleInboxRefresh(accountId);
        pendingProgress = {accountId, folder, index, folders, completed, total};
        if (progressFrame !== null) return;
        progressFrame = requestAnimationFrame(() => {
          progressFrame = null;
          if (!pendingProgress || state.syncStatus?.phase !== "syncing" ||
              state.account?.id !== pendingProgress.accountId) return;
          const progress = pendingProgress;
          const label = $("#sync-label");
          const dot = document.createElement("i");
          dot.className = "status-dot";
          const folderName = folderNames[progress.folder] || progress.folder;
          const count = progress.total ? ` · ${progress.completed}/${progress.total}` : "";
          label.replaceChildren(dot, document.createTextNode(
            ` ${folderName} (${progress.index}/${progress.folders})${count}`
          ));
        });
      });
      await listen("google-auth-progress", ({payload}) => {
        if (state.accountBusy) $("#account-result").textContent = payload;
      });
      await listen("bulk-delete-progress", ({payload}) => {
        const [operationId, done, total] = payload;
        if (operationId !== state.bulkOperationId) return;
        const progress = $("#bulk-progress");
        progress.max = Math.max(total, 1);
        progress.value = done;
        $("#bulk-count").textContent = `Usuwanie: ${done} / ${total}`;
      });
      await listen("mail-sync-complete", async ({payload}) => {
        if (!state.online || state.account?.id !== payload) {
          return;
        }
        window.clearTimeout(cacheRefreshTimer);
        cacheRefreshTimer = null;
        syncGoogleServices();
        syncGmailLabels();
        if (state.view !== "mail") {
          mailViewDirty = true;
          syncFolderCounts();
          return;
        }
        try {
          await syncFolderCounts();
          await loadThreads();
        } catch (error) {
          console.error("Odświeżanie widoku po synchronizacji:", error);
        }
      });
      await listen("compose-files-added", ({payload}) => addComposeFiles(payload));
      await listen("compose-files-error", ({payload}) => toast(payload, "error"));
      await listen("compose-drag-state", ({payload}) => {
        $("#compose-scrim .compose-window").classList.toggle(
          "drag-active", Boolean(payload && state.composer));
      });
    } catch (error) {
      console.warn("Nasłuchiwanie synchronizacji jest niedostępne:", error);
    }
  }
  applySyncStatus(await call("get_sync_status"));
  await refreshOfflineQueue();
}

async function updateSyncPreferences() {
  const preferences = {
    ...state.syncStatus.preferences,
    enabled: $("#auto-sync-enabled").checked,
    notifications: $("#sync-notifications").checked,
    intervalSeconds: Number($("#sync-interval").value),
  };
  try {
    applySyncStatus(await call("set_sync_preferences", {preferences}));
  } catch (error) {
    toast(`Nie udało się zapisać ustawień: ${errorText(error)}`, "error");
  }
  renderSettings();
}

async function initialize() {
  setTheme(readPreference("goshawk-theme", "light"));
  setDensity(readPreference("goshawk-density", "comfortable"));
  const followSystem = () => {
    if (state.themePreference === "system")
      setTheme("system");
  };
  if (systemDark?.addEventListener)
    systemDark.addEventListener("change", followSystem);
  else
    systemDark?.addListener?.(followSystem);
  let data;
  try {
    data = await call("bootstrap");
  } catch (error) {
    toast(`Nie udało się otworzyć lokalnej bazy: ${errorText(error)}`, "error");
    $("#thread-list").innerHTML = [
      '<div class="thread-list-empty">',
      "<strong>Nie można połączyć z bazą demo</strong>",
      "<span>Uruchom aplikację jako klienta Tauri.</span>",
      "</div>",
    ].join("");
    return;
  }
  try {
    applyAccount(data);
    if (!state.online) {
      await bindSyncEvents();
      showAccountDialog();
      $("#account-email").focus();
      return;
    }
    state.events = data.events;
    state.categories = data.categories || [];
    restoreView();
    renderGmailLabels();
    syncCounts(data.folders);
    state.threads = data.threads || [];
    renderThreads();
    if (state.folder !== "inbox" || state.unifiedInbox) {
      await loadThreads(false);
    } else if (state.threads.length) {
      selectThread(state.threads[0].id, false).catch(console.warn);
    }
    // Dane dodatkowe nie opóźniają wyświetlenia lokalnej skrzynki.
    await bindSyncEvents();
    await openRequestedMessage().catch(console.warn);
    refreshContacts().then(updateContactViews).catch(console.warn);
    refreshHistoryAvailability().catch(console.warn);
    syncGoogleServices();
    syncGmailLabels();
  } catch (error) {
    // The database is open; only rendering failed. Keep the list usable.
    console.error(error);
    toast(`Nie udało się wyświetlić wiadomości: ${errorText(error)}`, "error");
  }
}

function currentFocusFilter() {
  if (state.folder !== "inbox" || state.remoteSearch)
    return null;
  return state.focus === "focused" ? true : null;
}

async function loadThreads(keepSelection = true) {
  const previous = keepSelection ? state.selectedId : null;
  const request = (state.listRequest = (state.listRequest || 0) + 1);
  const account = state.account?.id;
  const folder = state.folder;
  const query = state.query.trim();
  const focus = currentFocusFilter();
  const filters = {
    ...state.quickFilters,
    categoryId: folder === "gmail-labels" ? state.gmailLabelId : state.quickFilters.categoryId,
  };
  const filterVersion = JSON.stringify(filters);
  let threads;
  if (state.unifiedInbox && folder === "inbox" && !state.remoteSearch) {
    const items = await call("unified_inbox", {query, focused: focus, filters});
    threads = items.map(accountThread);
  } else {
    threads = state.remoteSearch?.results || await call("list_threads", {
      folder,
      query,
      focused: focus,
      filters,
    });
  }
  const currentFilters = {
    ...state.quickFilters,
    categoryId: state.folder === "gmail-labels" ? state.gmailLabelId : state.quickFilters.categoryId,
  };
  if (request !== state.listRequest || state.account?.id !== account || state.folder !== folder ||
      state.query.trim() !== query || currentFocusFilter() !== focus ||
      JSON.stringify(currentFilters) !== filterVersion) {
    return;
  }
  state.threads = threads;
  const visible = new Set(state.threads.map((thread) => thread.id));
  state.checkedThreads = new Set([...state.checkedThreads].filter((id) => visible.has(id)));
  renderThreads();
  if (previous && state.threads.some((thread) => thread.id === previous)) {
    await selectThread(previous, false);
  } else if (state.threads.length) {
    const first = state.threads.find((thread) => thread.accountId === state.account?.id) ||
      state.threads[0];
    await selectThread(first.id, false);
  } else {
    state.selectedId = null;
    state.currentConversation = null;
    state.threadRequest = (state.threadRequest || 0) + 1;
    $("#reader-content").classList.add("hidden");
    $("#reader-empty").classList.remove("hidden");
  }
  await refreshHistoryAvailability();
}

function accountThread({accountId, accountEmail, thread}) {
  return {
    ...thread,
    sourceId: thread.id,
    accountId,
    accountEmail,
    id: accountId + "::" + thread.id,
  };
}

async function refreshHistoryAvailability() {
  const folder = state.folder;
  const eligible = state.online && !state.remoteSearch && !state.query.trim() &&
    ["inbox", "sent", "archive", "junk", "deleted"].includes(folder) &&
    !Object.values(state.quickFilters).some(Boolean);
  if (!eligible) {
    state.history = {folder, available: false, loading: false, error: false};
    renderHistoryFooter();
    return;
  }
  if (state.history.folder === folder && state.history.loading) return;
  try {
    const available = await call("history_available", {folder});
    if (state.folder !== folder) return;
    state.history = {folder, available: Boolean(available), loading: false, error: false};
    renderHistoryFooter();
  } catch {
    state.history = {folder, available: false, loading: false, error: false};
  }
}

function renderHistoryFooter() {
  const list = $("#thread-list");
  $(".history-footer", list)?.remove();
  if (!state.history.available || state.history.folder !== state.folder) return;
  const footer = document.createElement("div");
  footer.className = "history-footer";
  const button = document.createElement("button");
  button.type = "button";
  button.className = "text-button";
  button.textContent = state.history.loading ? "Ładowanie starszych wiadomości…" :
    state.history.error ? "Ponów pobieranie historii" : "Wczytaj starsze wiadomości";
  button.disabled = state.history.loading;
  button.addEventListener("click", loadOlderMail);
  footer.append(button);
  list.append(footer);
}

async function loadOlderMail() {
  if (!state.history.available || state.history.loading) return;
  const folder = state.folder;
  const account = state.account?.id;
  const list = $("#thread-list");
  const bounds = list.getBoundingClientRect();
  const anchor = [...list.querySelectorAll(".thread-card")]
    .find((card) => card.getBoundingClientRect().bottom > bounds.top);
  const anchorId = anchor?.dataset.id;
  const offset = anchor ? anchor.getBoundingClientRect().top - bounds.top : 0;
  const previousScroll = list.scrollTop;
  state.history.loading = true;
  state.history.error = false;
  renderHistoryFooter();
  try {
    const more = await call("load_older_mail", {folder});
    if (state.folder !== folder || state.account?.id !== account) return;
    const threads = await call("list_threads", {
      folder, query: "", focused: currentFocusFilter(), filters: state.quickFilters,
    });
    if (state.folder !== folder || state.account?.id !== account) return;
    state.threads = threads;
    state.history.available = Boolean(more);
    renderThreads();
    const restored = anchorId && list.querySelector(`.thread-card[data-id="${CSS.escape(anchorId)}"]`);
    if (restored) {
      list.scrollTop += restored.getBoundingClientRect().top - bounds.top - offset;
    } else {
      list.scrollTop = previousScroll;
    }
  } catch (error) {
    if (state.folder === folder) {
      state.history.error = true;
      toast(friendlySyncError(error), "error");
    }
  } finally {
    if (state.folder === folder) {
      state.history.loading = false;
      renderHistoryFooter();
    }
  }
}

function renderThreads() {
  sortThreads();
  const list = $("#thread-list");
  renderLocalCategories();
  const selectedCategory = state.categories.find(
      (category) => category.id === state.quickFilters.categoryId);
  $("#folder-title").textContent = state.remoteSearch ? "Wyniki z całej skrzynki" :
    state.folder === "all-mail" ? selectedCategory?.name || "Wszystkie wiadomości" :
    state.folder === "gmail-labels"
    ? state.gmailLabelName
    : state.unifiedInbox && state.folder === "inbox" ? "Wspólne odebrane"
    : folderNames[state.folder] || "Odebrane";
  $("#thread-total").textContent =
      `${state.threads.length} ${state.threads.length === 1 ? "konwersacja" : "konwersacji"}`;
  $("#focus-tabs").classList.toggle("hidden", state.folder !== "inbox" || !!state.remoteSearch);
  $$(".focus-tab").forEach((button) => {
    const active = button.dataset.focus === state.focus;
    button.classList.toggle("active", active);
    button.setAttribute("aria-pressed", String(active));
  });
  renderQuickFilters();
  renderBulkToolbar();
  if (!state.threads.length) {
    threadRows.clear();
    list.innerHTML = [
      '<div class="thread-list-empty">',
      "<span>✦</span>",
      "<strong>Tu jest spokojnie</strong>",
      "<span>Nie ma wiadomości spełniających te kryteria.</span>",
      "</div>",
    ].join("");
    renderHistoryFooter();
    return;
  }
  let lastGroup = null;
  const rows = state.threads
          .map((thread) => {
            const group = ["newest", "oldest"].includes(state.sortOrder)
              ? dateGroup(thread.received_at)
              : null;
            const heading = group && group !== lastGroup ?
                `<div class="thread-group-label" role="presentation">${safeText(group)}</div>` :
                "";
            lastGroup = group;
            const time = shortTime(thread.received_at) || thread.time_label;
            const files = thread.attachments?.length || 0;
            const movePending = state.offlineQueue.threadIds?.includes(thread.id);
            const attachmentMarkup = thread.attachment ?
                [
                  '<span class="attachment-pill" title="Załączniki">',
                  '<svg viewBox="0 0 24 24">',
                  '<path d="m8 12.5 6.7-6.7a3 3 0 0 1 4.2 4.2',
                  'l-8.5 8.5a5 5 0 0 1-7.1-7.1l8.5-8.5"></path>',
                  "</svg>",
                  `${files || ""}</span>`,
                ].join("") :
                "";
            const tags = (thread.categories || [])
                             .slice(0, 2)
                             .map(
                                 (category) => `<span class="thread-tag" style="--category-color:${
                                     safeColor(category.color)}">${safeText(category.name)}</span>`)
                             .join("");
            const moreTags = (thread.categories || []).length > 2 ?
                `<span class="thread-tag more">+${thread.categories.length - 2}</span>` :
                "";
            const markup = `${heading}
    <article class="thread-card ${thread.unread ? "unread" : ""} ${state.checkedThreads.has(thread.id) ? "checked" : ""} ${
                state.selectedId === thread.id ?
                    "selected" :
                    ""}" data-id="${safeText(thread.id)}" tabindex="0" role="button" aria-label="${
                safeText(thread.sender)} — ${safeText(thread.subject)}">
      <div class="thread-main">
            <input class="thread-check" type="checkbox" data-check-thread="${safeText(thread.id)}"
        aria-label="Zaznacz konwersację: ${safeText(thread.subject)}"
        ${state.checkedThreads.has(thread.id) ? "checked" : ""}
        ${state.bulkBusy || (state.unifiedInbox && state.folder === "inbox") ? "disabled" : ""}>
       <span class="sender-avatar" style="background:${
                safeColor(
                    thread.color)}">${safeText(thread.initials)}</span><div class="thread-copy">
        <div class="thread-line-one"><span class="thread-sender">${
                safeText(contactName(thread.sender_email, thread.sender))}</span><time class="thread-time" datetime="${
                safeText(thread.received_at)}">${safeText(time)}</time></div>
        <div class="thread-subject">${safeText(thread.subject)}</div>
        <div class="thread-preview">${safeText(thread.preview)}</div>
        <div class="thread-meta">${thread.folder === "inbox" && !state.remoteSearch
          ? `<button type="button" class="priority-toggle" data-priority-thread="${safeText(thread.id)}"
               aria-pressed="${Boolean(thread.focused)}"
               title="${thread.focused ? "Usuń z priorytetowych" : "Dodaj do priorytetowych"}">
               ${thread.focused ? "★" : "☆"}</button>`
          : ""}${thread.accountEmail
          ? `<span class="thread-tag">${safeText(thread.accountEmail)}</span>` : ""}${movePending ? '<span class="thread-tag">W kolejce</span>' : ""}${
                thread.unread ? '<i class="unread-dot" title="Nieprzeczytana"></i>' :
                                ""}${attachmentMarkup}${
                (thread.conversation_count || thread.message_count || 1) > 1 ?
                    `<span class="thread-count-pill" title="Wiadomości w rozmowie">${
                        thread.conversation_count || thread.message_count}</span>` :
                    ""}${tags}${moreTags}${
                thread.flagged ? '<span class="flag-mini" title="Oflagowana">⚑</span>' : ""}</div>
      </div></div>
  </article>`;
            return {id: thread.id, markup};
          })
  ;
  reconcileThreadRows(list, rows);
  renderHistoryFooter();
}

function reconcileThreadRows(list, rows) {
  const next = new Map();
  const retained = new Set();
  let cursor = list.firstElementChild;
  for (const {id, markup} of rows) {
    let row = threadRows.get(id);
    if (!row || row.markup !== markup || !row.nodes.every((node) => node.parentNode === list)) {
      const template = document.createElement("template");
      template.innerHTML = markup;
      row = {markup, nodes: [...template.content.children]};
    }
    next.set(id, row);
    for (const node of row.nodes) {
      retained.add(node);
      if (node === cursor) {
        cursor = cursor.nextElementSibling;
      } else {
        list.insertBefore(node, cursor);
      }
    }
  }
  for (const node of [...list.children]) {
    if (!retained.has(node)) node.remove();
  }
  threadRows.clear();
  for (const [id, row] of next) threadRows.set(id, row);
}

function clearThreadChecks() {
  state.checkedThreads.clear();
  state.checkAnchor = null;
}

function renderBulkToolbar() {
  $("#bulk-toolbar").classList.toggle("hidden",
      state.folder === "gmail-labels" || !!state.remoteSearch ||
      (state.unifiedInbox && state.folder === "inbox"));
  const count = state.checkedThreads.size;
  const total = state.threads.length;
  const all = $("#bulk-select-all");
  all.checked = total > 0 && count === total;
  all.indeterminate = count > 0 && count < total;
  all.disabled = state.bulkBusy || total === 0;
  $("#bulk-count").textContent = count ? `Zaznaczono: ${count}` : "";
  $("#bulk-clear").classList.toggle("hidden", count === 0);
  $("#bulk-delete").classList.toggle("hidden", count === 0);
  $("#bulk-clear").disabled = state.bulkBusy;
  $("#bulk-delete").disabled = state.bulkBusy;
  $("#bulk-delete").textContent = state.folder === "deleted" ? "Usuń trwale" : "Usuń";
}

function updateThreadChecks() {
  $$(".thread-check").forEach((input) => {
    input.checked = state.checkedThreads.has(input.dataset.checkThread);
    input.disabled = state.bulkBusy || state.folder === "gmail-labels" ||
      (state.unifiedInbox && state.folder === "inbox");
    input.closest(".thread-card").classList.toggle("checked", input.checked);
  });
  renderBulkToolbar();
}

function checkThread(id, checked, range) {
  if (state.bulkBusy || state.folder === "gmail-labels" ||
      (state.unifiedInbox && state.folder === "inbox")) return;
  const ids = state.threads.map((thread) => thread.id);
  const start = ids.indexOf(state.checkAnchor);
  const end = ids.indexOf(id);
  const affected = range && start >= 0 && end >= 0
    ? ids.slice(Math.min(start, end), Math.max(start, end) + 1)
    : [id];
  affected.forEach((item) => {
    if (checked) state.checkedThreads.add(item);
    else state.checkedThreads.delete(item);
  });
  state.checkAnchor = id;
  updateThreadChecks();
}

async function deleteCheckedThreads() {
  if (state.bulkBusy || !state.checkedThreads.size) return;
  const ids = [...state.checkedThreads];
  const permanent = state.folder === "deleted";
  const accountId = state.account?.id;
  if (permanent && !await confirmTrashDeletion(ids.length, true)) return;

  state.bulkBusy = true;
  state.bulkOperationId = String(Date.now());
  const progress = $("#bulk-progress");
  progress.max = ids.length;
  progress.value = 0;
  progress.classList.remove("hidden");
  updateThreadChecks();
  $("#bulk-count").textContent = `Usuwanie: 0 / ${ids.length}`;
  try {
    const result = await call("delete_threads", {
      ids, permanent, operationId: state.bulkOperationId,
    });
    if (state.account?.id !== accountId) return;
    result.succeeded.forEach((id) => state.checkedThreads.delete(id));
    if (result.failed.length) {
      toast(`Usunięto: ${result.succeeded.length}, błędy: ${result.failed.length}. ` +
        errorText(result.failed[0][1]), "error");
    } else {
      const queued = result.queued?.length || 0;
      toast(queued
        ? `Dodano do kolejki usuwania: ${queued}`
        : `Usunięto konwersacje: ${result.succeeded.length}`);
    }
    await syncFolderCounts();
    await loadThreads(false);
    await refreshOfflineQueue();
    if (state.online && !result.queued?.length && state.account?.id === accountId) {
      // Cache jest już zaktualizowany. Pełne pobranie nie blokuje listy.
      call("sync_account").then(async () => {
        if (state.account?.id !== accountId) return;
        await syncFolderCounts();
        await loadThreads();
      }).catch((error) => console.warn("Synchronizacja po usuwaniu:", error));
    }
  } catch (error) {
    toast(`Nie udało się usunąć konwersacji: ${errorText(error)}`, "error");
  } finally {
    state.bulkBusy = false;
    state.bulkOperationId = null;
    $("#bulk-progress").classList.add("hidden");
    updateThreadChecks();
  }
}

function renderQuickFilters() {
  const strip = $("#quick-filters");
  const scrollLeft = strip.scrollLeft;
  const filters = [
    ["unread", "Nieprzeczytane"],
    ["flagged", "Oflagowane"],
    ["hasAttachments", "Załączniki"],
    ["today", "Dzisiaj"],
  ];
  const buttons = filters.map(
      ([id, label]) => `<button class="filter-chip ${
          state.quickFilters[id] ? "active" : ""}" data-filter="${id}">${label}</button>`);
  buttons.push(...state.categories.map(
      (category) => `<button class="filter-chip category-chip ${
          state.quickFilters.categoryId === category.id ?
              "active" :
              ""}" title="${safeText(category.name)}" data-category-filter="${safeText(category.id)}" style="--category-color:${
          safeColor(category.color)}">${safeText(category.name)}</button>`));
  strip.innerHTML = buttons.join("");
  strip.scrollLeft = scrollLeft;
  updateFilterScroll();
}

function sortThreads() {
  const compareText = (left, right) =>
    String(left || "").localeCompare(String(right || ""), "pl", {sensitivity: "base"});
  const timestamp = (thread) => Date.parse(thread.received_at) || 0;
  state.threads.sort((left, right) => {
    if (state.sortOrder === "sender") {
      return compareText(
        contactName(left.sender_email, left.sender),
        contactName(right.sender_email, right.sender),
      ) || timestamp(right) - timestamp(left);
    }
    if (state.sortOrder === "subject") {
      return compareText(left.subject, right.subject) || timestamp(right) - timestamp(left);
    }
    if (state.sortOrder === "oldest") return timestamp(left) - timestamp(right);
    return timestamp(right) - timestamp(left);
  });
}

function updateFilterScroll() {
  const strip = $("#quick-filters");
  const wrapper = $(".quick-filter-strip");
  const overflow = strip.scrollWidth > wrapper.clientWidth + 1;
  wrapper.classList.toggle("has-overflow", overflow);
  $("#filters-left").disabled = !overflow || strip.scrollLeft <= 1;
  $("#filters-right").disabled = !overflow ||
    strip.scrollLeft + strip.clientWidth >= strip.scrollWidth - 1;
}

function updateSortMenu() {
  $$("#sort-menu [data-sort]").forEach((button) => {
    const active = button.dataset.sort === state.sortOrder;
    button.classList.toggle("active", active);
    button.setAttribute("aria-pressed", String(active));
  });
}

function closeSortMenu() {
  $("#sort-menu").classList.add("hidden");
  $("#sort-button").setAttribute("aria-expanded", "false");
}

function closeListMoreMenu() {
  $("#list-more-menu").classList.add("hidden");
  $("#list-more").setAttribute("aria-expanded", "false");
}

function conversationVersion(id) {
  const thread = state.threads.find((item) => item.id === id);
  if (!thread) return null;
  return JSON.stringify([
    thread.folder, thread.received_at, thread.subject, thread.preview,
    thread.unread, thread.flagged, thread.focused, thread.message_count, thread.conversation_count,
    thread.attachments, thread.categories,
  ]);
}

function cacheConversation(id, version, conversation) {
  conversationCache.delete(id);
  // Duże rozmowy pozostają w czytniku, ale nie zajmują dodatkowo miejsca w cache.
  const messages = conversation.messages || [];
  const bodyCharacters = messages.reduce(
      (total, message) => total + String(message.bodyHtml || "").length, 0);
  const estimatedBytes = 2 * (bodyCharacters + (conversation.thread.body_html || "").length)
      + messages.length * 1024;
  if (estimatedBytes > conversationCacheLimit) return;

  conversationCache.set(id, {version, conversation, estimatedBytes});
  let totalBytes = [...conversationCache.values()]
    .reduce((total, entry) => total + entry.estimatedBytes, 0);
  while (conversationCache.size > conversationCacheEntries
      || totalBytes > conversationCacheLimit) {
    const oldest = conversationCache.keys().next().value;
    totalBytes -= conversationCache.get(oldest).estimatedBytes;
    conversationCache.delete(oldest);
  }
}

let unifiedAccountSwitch = Promise.resolve();
let selectionIntent = 0;

async function selectThread(id, markRead = true) {
  const intent = ++selectionIntent;
  const item = state.threads.find((thread) => thread.id === id);
  const sourceId = item?.sourceId || id;
  if (item?.accountId) {
    if (item.accountId !== state.account?.id) $("#reader-content").classList.add("hidden");
    unifiedAccountSwitch = unifiedAccountSwitch.catch(() => {}).then(async () => {
      if (state.account?.id === item.accountId) return;
      await call("switch_account", {online: true, accountId: item.accountId});
      const search = state.remoteSearch;
      applyAccount(await call("bootstrap"));
      state.remoteSearch = search;
    });
    await unifiedAccountSwitch;
    if (intent !== selectionIntent) return;
  }
  const previous = state.selectedId;
  state.selectedId = id;
  const request = (state.threadRequest = (state.threadRequest || 0) + 1);
  if (previous !== id) {
    $$(".thread-card.selected").forEach((card) => card.classList.remove("selected"));
    $$(".thread-card").find((card) => card.dataset.id === id)?.classList.add("selected");
  }
  const version = conversationVersion(id);
  const cached = conversationCache.get(id);
  let conversation = cached && version !== null && cached.version === version
    ? cached.conversation
    : await call("get_thread", {id: sourceId});
  if (request !== state.threadRequest)
    return;  // a newer selection won
  if (!conversation) {
    toast("Ta rozmowa nie jest już dostępna.", "error");
    return;
  }
  if (conversation !== cached?.conversation) {
    conversation.messages = (conversation.messages || []).map(normalizeMessage);
  }
  cacheConversation(id, version, conversation);
  const thread = conversation.thread;
  const changedConversation = state.currentConversation?.thread.id !== thread.id;
  state.currentConversation = conversation;
  if (changedConversation || state.readerVersion !== version) {
    renderReader(conversation);
  }
  state.readerVersion = version;
  $("#reader-empty").classList.add("hidden");
  $("#reader-content").classList.remove("hidden");
  if (markRead && thread.unread) {
    try {
      await call("set_read", {id: sourceId, unread: false});
    } catch (error) {
      toast(`Nie udało się oznaczyć wiadomości: ${errorText(error)}`, "error");
      return;
    }
    if (request !== state.threadRequest) return;
    thread.unread = false;
    conversation.messages.forEach((message) => {
      if (!state.online || message.id.startsWith(`imap-${thread.folder}-`)) {
        message.unread = false;
      }
    });
    const local = state.threads.find((item) => item.id === id);
    if (local)
      local.unread = false;
    state.readerVersion = conversationVersion(id);
    cacheConversation(id, state.readerVersion, conversation);
    renderThreads();
    syncFolderCounts();
    renderReader(conversation);
  }
  if (changedConversation) {
    $(".message-wrap", $("#reader-content"))?.classList.add("reader-enter");
  }
}

// MailMessage is serialized with camelCase keys. Accept
// the older snake_case spelling too, so a provider that predates the contract
// cannot break the reader.
function normalizeMessage(message) {
  const pick = (camel, snake, fallback = "") => message?.[camel] ?? message?.[snake] ?? fallback;
  return {
    ...message,
    senderEmail: pick("senderEmail", "sender_email"),
    receivedAt: pick("receivedAt", "received_at"),
    bodyHtml: pick("bodyHtml", "body_html"),
    readReceiptRequested: Boolean(pick("readReceiptRequested", "read_receipt_requested", false)),
    readReceiptSent: Boolean(pick("readReceiptSent", "read_receipt_sent", false)),
    attachments: (message?.attachments ||
                  []).map((file) => ({
                            ...file,
                            mimeType: file.mimeType ?? file.mime_type ?? "application/octet-stream",
                            sizeBytes: file.sizeBytes ?? file.size_bytes ?? 0,
                          })),
  };
}

// Intl.DateTimeFormat#format throws RangeError ("date value is not finite"
// in WebKitGTK) for invalid dates, so every date coming from the backend goes
// through a guarded formatter.
function clockTime(value) {
  const date = new Date(value);
  if (Number.isNaN(date.getTime()))
    return "—";
  return new Intl.DateTimeFormat("pl-PL", {hour: "2-digit", minute: "2-digit"}).format(date);
}

function formatLongDate(value) {
  const date = new Date(value);
  if (Number.isNaN(date.getTime()))
    return "—";
  return new Intl
      .DateTimeFormat(
          "pl-PL",
          {
            weekday: "short",
            day: "numeric",
            month: "short",
            year: "numeric",
            hour: "2-digit",
            minute: "2-digit",
          })
      .format(date);
}

function formatBytes(bytes) {
  if (!bytes)
    return "rozmiar nieznany";
  if (bytes < 1024)
    return `${bytes} B`;
  const size = bytes / 1024;
  return size < 1024 ? `${size.toFixed(0)} KB` : `${(size / 1024).toFixed(1).replace(".", ",")} MB`;
}

function htmlToPlain(source) {
  const container = document.createElement("div");
  container.innerHTML = sanitizeMailHtml(source);
  container.querySelectorAll("p, br, li").forEach((node) => node.append("\n"));
  return (container.textContent || "").replace(/\n{3,}/g, "\n\n").trim();
}

function renderAttachments(files) {
  if (!files?.length)
    return "";
  return `<section class="attachment-section"><div class="attachment-heading"><strong>${
      files.length} ${
      files.length === 1 ?
          "załącznik" :
          "załączniki"}</strong><span>Pliki wiadomości</span></div><div class="attachment-list">${
      files
          .map((file) => {
            const filename = String(file.filename || "bez nazwy");
            const extension = filename.includes(".") ? filename.split(".").pop().toLowerCase() : "";
            const kind = ({
                           fig: "fig",
                           pdf: "pdf",
                           png: "image",
                           jpg: "image",
                           jpeg: "image",
                           docx: "doc",
                           pptx: "slides",
                           xlsx: "sheet"
                         })[extension] ||
                "";
            const label = (extension || "plik").slice(0, 4).toUpperCase();
            const inlineLabel = file.inline ? " · obraz w treści" : "";
            const mimeType = safeText(file.mimeType);
            const safeFilename = safeText(filename);
            const safeLabel = safeText(label);
            const formattedSize = safeText(formatBytes(file.sizeBytes));
            const threadId = state.currentConversation?.thread.id || "";
            const canSave = file.id.startsWith("outgoing-") ||
              (state.online && (threadId.startsWith("imap-") || threadId.startsWith("gmail-")));
            const canPreview = canSave &&
              ["pdf", "png", "jpg", "jpeg", "webp", "gif"].includes(extension);
            const disabled = canSave ? "" : "disabled";
            const actionLabel = canSave ? "Zapisz załącznik" : "Plik dostępny na koncie IMAP";

            return `
              <div class="attachment-card">
                <span class="file-icon ${kind}">${safeLabel}</span>
                <span class="file-copy">
                  <strong>${safeFilename}</strong>
                  <small>${formattedSize} · ${mimeType}${inlineLabel}</small>
                </span>
                <span class="attachment-actions">
                  ${canPreview ? `<button type="button" class="text-button"
                    data-preview-attachment="${safeText(file.id)}"
                    data-filename="${safeFilename}">Podgląd</button>` : ""}
                  <button type="button" class="text-button" data-save-attachment="${safeText(file.id)}"
                    aria-label="${actionLabel}: ${safeFilename}" ${disabled}>Zapisz</button>
                </span>
              </div>`;
          })
          .join("")}</div></section>`;
}

let attachmentPreview = null;
let previewOpening = false;
let previewGeneration = 0;

function showPreviewPage(page) {
  attachmentPreview = {id: page.id, page: page.page, pages: page.pages, zoom: 1};
  const image = $("#preview-image");
  image.src = `data:${page.mime};base64,${page.data}`;
  image.style.width = "auto";
  image.style.maxWidth = "100%";
  image.hidden = false;
  $("#preview-status").textContent = "";
  $("#preview-page-label").textContent = `${page.page + 1} / ${page.pages}`;
  $("#preview-prev").disabled = page.page === 0;
  $("#preview-next").disabled = page.page + 1 >= page.pages;
}

async function openAttachmentPreview(threadId, attachmentId, filename) {
  if (previewOpening) return;
  previewOpening = true;
  const generation = ++previewGeneration;
  $("#preview-title").textContent = filename || "Podgląd załącznika";
  $("#preview-status").textContent = "Pobieranie podglądu…";
  $("#attachment-preview-scrim").classList.remove("hidden");
  $("#preview-close").focus();
  try {
    const page = await call("open_attachment_preview", {threadId, attachmentId});
    if (generation !== previewGeneration) {
      await call("close_attachment_preview", {id: page.id});
      return;
    }
    showPreviewPage(page);
  } catch (error) {
    if (generation === previewGeneration) {
      $("#preview-status").textContent = `Nie można otworzyć podglądu: ${errorText(error)}`;
    }
  } finally {
    previewOpening = false;
  }
}

function closeAttachmentPreview() {
  previewGeneration++;
  const id = attachmentPreview?.id;
  attachmentPreview = null;
  const image = $("#preview-image");
  image.removeAttribute("src");
  image.hidden = true;
  $("#preview-page-label").textContent = "";
  $("#attachment-preview-scrim").classList.add("hidden");
  if (id) call("close_attachment_preview", {id}).catch(console.warn);
}

async function changePreviewPage(offset) {
  const current = attachmentPreview;
  if (!current) return;
  const page = current.page + offset;
  if (page < 0 || page >= current.pages) return;
  $("#preview-prev").disabled = true;
  $("#preview-next").disabled = true;
  try {
    const result = await call("preview_pdf_page", {id: current.id, page});
    if (attachmentPreview === current) showPreviewPage(result);
  } catch (error) {
    if (attachmentPreview === current) {
      $("#preview-status").textContent = errorText(error);
      $("#preview-prev").disabled = current.page === 0;
      $("#preview-next").disabled = current.page + 1 >= current.pages;
    }
  }
}

function zoomAttachmentPreview(factor) {
  if (!attachmentPreview) return;
  attachmentPreview.zoom = Math.max(0.5, Math.min(3, attachmentPreview.zoom * factor));
  const image = $("#preview-image");
  const available = $(".preview-viewport").clientWidth - 32;
  const baseWidth = Math.min(image.naturalWidth, available);
  image.style.maxWidth = "none";
  image.style.width = `${baseWidth * attachmentPreview.zoom}px`;
}

function renderReader(conversation) {
  const thread = conversation.thread;
  const messages = conversation.messages || [];
  const categoryControls =
      state.categories
          .filter((category) => !thread.id.startsWith("gmail-") ||
            category.id.startsWith("gmail-label:") || category.id.startsWith("local-cat:"))
          .map((category) => {
            const active = thread.categories?.some((item) => item.id === category.id);
            return `<button class="thread-category-button ${
                active ? "" : "inactive"}" data-toggle-category="${
                safeText(category.id)}" style="--category-color:${safeColor(category.color)}">${
                safeText(category.name)}${active ? " ✓" : " +"}</button>`;
          })
          .join("");
  const conversationHtml =
      messages
          .map((message, index) => {
            const plainPreview = htmlToPlain(message.bodyHtml).replace(/\s+/g, " ").slice(0, 120);
            const recipient = message.to || "—";
            const cc = message.cc ?
                `<div class="message-recipient">DW: ${safeText(message.cc)}</div>` :
                "";
            const receipt = message.readReceiptRequested ?
                `<div class="receipt-request"><span>${
                    message.readReceiptSent ? "Potwierdzenie odczytu zapisane lokalnie." :
                                              "Nadawca prosi o potwierdzenie odczytu."}</span>${
                    message.readReceiptSent ?
                        "" :
                        `<button data-send-receipt="${
                            safeText(message.id)}">Potwierdź odczyt</button>`}</div>` :
                "";
            const open = index === messages.length - 1 || message.unread;
            const attachmentIndicator = message.attachments?.length ?
                ' <span class="summary-clip" title="Załączniki">📎</span>' :
                "";
            const avatarColor = safeColor(message.color);
            const senderName = safeText(contactName(message.senderEmail, message.sender));
            const senderAddress = safeText(message.senderEmail);
            const senderInitials = safeText(message.initials);
            const previewText = safeText(plainPreview);
            const receivedAt = formatLongDate(message.receivedAt);
            const messageBody = open ? sanitizeMailHtml(message.bodyHtml) : "";
            const openAttribute = open ? "open" : "";

            return `
              <details class="conversation-message" data-message-index="${index}" ${openAttribute}>
                <summary>
                  <span class="message-avatar" style="background: ${avatarColor}">
                    ${senderInitials}
                  </span>
                  <span class="conversation-summary-copy">
                    <strong>${senderName}${attachmentIndicator}</strong>
                    <small>${previewText}</small>
                  </span>
                  <time class="conversation-date">${receivedAt}</time>
                </summary>
                <div class="message-header">
                  <div class="message-meta">
                    <div class="message-sender-line">
                      <strong>${senderName}</strong>
                      <span class="message-address">&lt;${senderAddress}&gt;</span>
                      <button class="text-button" type="button" data-add-sender="${index}">
                        Dodaj do kontaktów
                      </button>
                    </div>
                    <div class="message-recipient">Do: ${safeText(recipient)}</div>
                    ${cc}
                  </div>
                </div>
                <div class="message-body">${messageBody}</div>
                ${renderAttachments(message.attachments)}
                ${receipt}
              </details>`;
          })
          .join("");
  const actionButton = (action, title, icon, options = {}) => {
    const className = options.danger ? "reader-action danger" : "reader-action";
    const ariaLabel = options.ariaLabel || title;
    const pressedAttribute =
        options.pressed === undefined ? "" : ` aria-pressed="${options.pressed}"`;

    return [
      `<button class="${className}" data-action="${action}"`,
      ` title="${title}" aria-label="${ariaLabel}"${pressedAttribute}>`,
      icon,
      "</button>",
    ].join("");
  };
  const icon = (pathParts) => ['<svg viewBox="0 0 24 24">',
                               `<path d="${pathParts.join("")}"></path>`,
                               "</svg>",
  ].join("");
  const actionIcons = {
    reply: icon([
      "M10 5 4 11l6 6",
      "M4 11h10l5 4v4",
    ]),
    replyAll: icon([
      "M8 5 2 11l6 6 M13 5l-6 6 6 6",
      "M8 11h8l5 4v4",
    ]),
    forward: icon([
      "M14 5l6 6-6 6",
      "M20 11H10l-5 4v4",
    ]),
    archive: icon([
      "M3 7l3-3h12l3 3v3H3Z",
      "M5 10v8l2 2h10l2-2v-8 M9 13h6",
    ]),
    delete: icon([
      "M4 7h16 M9 7V4h6v3",
      "M6 7l1 11 2 2h6l2-2 1-11 M10 10v6 M14 10v6",
    ]),
    flag: icon([
      "M6 21V4 M6 5l6-2 7 3-3 4 3 4-7-3-6 2",
    ]),
    priority: icon([
      "M12 3l2.8 5.7 6.2.9-4.5 4.4 1.1 6.2-5.6-3-5.6 3 1.1-6.2-4.5-4.4 6.2-.9Z",
    ]),
    markUnread: [
      '<svg viewBox="0 0 24 24">',
      '<path d="M3 8l3-3h11l3 3v10l-3 2H6l-3-3Z M3 9l8 5 8-5"></path>',
      '<circle cx="20" cy="5" r="2" fill="currentColor" stroke="none"></circle>',
      "</svg>",
    ].join(""),
    expand: icon([
      "M7 9l5-5 5 5 M7 15l5 5 5-5",
    ]),
  };
  const actionMarkup = [
    actionButton("reply", "Odpowiedz", actionIcons.reply),
    actionButton("reply-all", "Odpowiedz wszystkim", actionIcons.replyAll),
    actionButton("forward", "Przekaż", actionIcons.forward),
    '<span class="action-separator"></span>',
    actionButton(
        "archive",
        thread.message_count > 1 ? "Archiwizuj rozmowę w tym folderze" : "Archiwizuj",
        actionIcons.archive),
    actionButton(
        "delete",
        thread.folder === "deleted"
          ? "Usuń rozmowę z Kosza"
          : thread.message_count > 1 ? "Usuń rozmowę z tego folderu" : "Usuń",
        actionIcons.delete,
        {danger: true}),
    actionButton("flag", "Oflaguj rozmowę w tym folderze", actionIcons.flag, {
      pressed: thread.flagged,
    }),
    actionButton("mark-unread", "Oznacz jako nieprzeczytane (U)", actionIcons.markUnread, {
      ariaLabel: "Oznacz jako nieprzeczytane"
    }),
  ];
  if (thread.folder === "inbox") {
    actionMarkup.push(actionButton(
        "priority",
        thread.focused ? "Usuń z priorytetowych" : "Dodaj do priorytetowych",
        actionIcons.priority,
        {pressed: thread.focused}));
    actionMarkup.push(actionButton("remind", "Przypomnij później", icon(["M12 3a9 9 0 1 0 0 18 9 9 0 0 0 0-18", "M12 7v5l3 2"])));
  }
  if (messages.length > 1) {
    actionMarkup.push(
        '<span class="action-separator"></span>',
        actionButton("toggle-expand", "Rozwiń / zwiń wszystkie", actionIcons.expand, {
          ariaLabel: "Rozwiń lub zwiń wszystkie wiadomości"
        }));
  }
  $("#reader-content").innerHTML = `
    <div class="reader-toolbar"><div class="reader-breadcrumb"><span>${
      safeText(folderNames[thread.folder] || "Odebrane")}</span><span>›</span><strong>${
      safeText(thread.subject)}</strong></div><div class="reader-actions">${
      actionMarkup.join("")}</div></div>
    ${!thread.id.startsWith("gmail-") ? `
      <details class="move-menu">
        <summary>Przenieś do folderu</summary>
        <button type="button" data-move-folder="archive">Archiwum</button>
        <button type="button" data-move-folder="junk">Niechciane</button>
        <button type="button" data-move-folder="deleted">Kosz</button>
      </details>` : ""}
    <div class="message-wrap"><div class="message-subject-row"><div><h2 class="message-subject">${
      safeText(thread.subject)}</h2><span class="message-label ${thread.focused ? "priority" : ""}">${thread.focused ? "Priorytetowe · " : ""}${
      messages.length} ${messages.length === 1 ? "wiadomość" : "wiadomości"}</span>${
      state.online && messages.length > 1
        ? `<span class="message-label">Akcje obejmują bieżący folder (${thread.message_count})</span>`
        : ""}${
      thread.flagged ?
          '<span class="message-label flagged">⚑ Oflagowane</span>' :
          ""}<div class="thread-categories category-toolbar">${categoryControls}</div></div></div>
      ${conversationHtml}
      <button class="quick-reply" data-action="reply">
        ${actionIcons.reply}
        <span>Odpowiedz w wątku…</span>
      </button>
    </div>`;
  $$("[data-move-folder]", $("#reader-content")).forEach((button) => {
    button.addEventListener("click", guarded(async () => {
      const folder = button.dataset.moveFolder;
      if (folder === thread.folder) {
        button.closest("details").open = false;
        return;
      }
      const operation = await call("move_thread_undoable", {id: thread.id, folder});
      showMoveUndo(`Przeniesiono: ${folderNames[folder] || folder}`, operation);
      await syncFolderCounts();
      await loadThreads(false);
    }, "Nie udało się przenieść rozmowy"));
  });
  $$("[data-action]", $("#reader-content")).forEach((button) => {
    if (thread.id.startsWith("gmail-") && ["archive", "delete"].includes(button.dataset.action)) {
      button.disabled = true;
      button.title = "Otwórz folder pocztowy, aby przenieść lub usunąć wiadomość.";
    }
    button.addEventListener("click", () => handleReaderAction(button.dataset.action, thread));
  });
  $$("[data-add-sender]", $("#reader-content"))
    .forEach((button) => button.addEventListener("click", () => {
      const message = messages[Number(button.dataset.addSender)];
      const existing = state.contacts.find(
        (contact) => contact.email.toLowerCase() === message.senderEmail.toLowerCase());
      if (existing?.readOnly) {
        toast("Ten kontakt jest już dostępny w Google.");
        return;
      }
      openContactEditor(existing || {name: message.sender, email: message.senderEmail});
    }));
  $$(".conversation-message", $("#reader-content")).forEach((details) => {
    const body = $(".message-body", details);
    const message = messages[Number(details.dataset.messageIndex)];
    details.addEventListener("toggle", () => {
      if (details.open && !body.hasChildNodes()) {
        body.innerHTML = sanitizeMailHtml(message.bodyHtml);
      } else if (!details.open) {
        // Zwolnij węzły treści zwiniętych wiadomości.
        body.replaceChildren();
      }
    });
  });
  $$(".message-body", $("#reader-content")).forEach((body) => {
    body.addEventListener("click", (event) => {
      const link = event.target.closest("a");
      if (!link || !body.contains(link)) return;
      event.preventDefault();
      handleExternalLink(link.getAttribute("href"));
    });
  });
  $$("[data-preview-attachment]", $("#reader-content"))
    .forEach((button) => button.addEventListener("click", () => {
      openAttachmentPreview(thread.id, button.dataset.previewAttachment, button.dataset.filename);
    }));
  $$('[data-save-attachment]', $("#reader-content"))
    .forEach((button) => button.addEventListener("click", async () => {
      button.disabled = true;
      try {
        const saved = await call("save_attachment", {
          threadId: thread.id,
          attachmentId: button.dataset.saveAttachment,
        });
        if (saved) {
          toast("Załącznik zapisany");
        }
      } catch (error) {
        toast(`Nie udało się zapisać załącznika: ${errorText(error)}`, "error");
      } finally {
        button.disabled = false;
      }
    }));
  $$("[data-toggle-category]", $("#reader-content"))
      .forEach((button) => button.addEventListener("click", guarded(async () => {
                                                     await call("toggle_category", {
                                                       threadId: thread.id,
                                                       categoryId: button.dataset.toggleCategory
                                                     });
                                                     conversationCache.delete(state.selectedId);
                                                     state.readerVersion = null;
                                                     await loadThreads();
                                                   }, "Nie udało się zmienić kategorii")));
  $$("[data-send-receipt]", $("#reader-content"))
      .forEach((button) => button.addEventListener("click", async () => {
        try {
          await call("send_read_receipt", {messageId: button.dataset.sendReceipt});
          await selectThread(state.selectedId, false);
          toast("Potwierdzenie zapisane w trybie demo");
        } catch (error) {
          toast(`Nie udało się zapisać potwierdzenia: ${errorText(error)}`, "error");
        }
      }));
}

// Links from mail bodies must never navigate the application webview. Until a
// vetted opener is wired up in the backend, show the real target and offer to
// copy it, so the user can check it before opening it in a browser.
async function copyText(text, okMessage, fallbackMessage) {
  try {
    await navigator.clipboard.writeText(text);
    toast(okMessage);
  } catch {
    toast(fallbackMessage);
  }
}

async function handleExternalLink(href) {
  const target = safeLinkTarget(href);
  if (!target) {
    toast("Ten link został zablokowany przez filtr bezpieczeństwa.", "error");
    return;
  }
  if (target.kind === "mailto") {
    const url = new URL(target.href);
    const params = url.searchParams;
    openComposer({
      to: decodeURIComponent(url.pathname || ""),
      subject: params.get("subject") || "",
      body: params.get("body") || "",
      title: "Nowa wiadomość",
    });
    return;
  }
  if (target.kind === "tel") {
    const number = target.href.slice(4);
    await copyText(number, `Skopiowano numer telefonu: ${number}`, `Numer telefonu: ${number}`);
    return;
  }
  const warning = target.kind === "insecure" ? " (połączenie nieszyfrowane http)" : "";
  await copyText(
      target.href,
      `Skopiowano adres linku${warning}: ${target.href}`,
      `Adres linku${warning}: ${target.href}`);
}

async function syncFolderCounts() {
  try {
    const folders = await call("get_folder_counts");
    syncCounts(folders);
  } catch { /* The current view stays usable if the counter refresh is delayed. */
  }
}

const handleReaderAction = guarded(readerAction, "Akcja na wiadomości nie powiodła się");

async function setThreadPriority(id) {
  const item = state.threads.find((thread) => thread.id === id);
  if (item?.accountId && item.accountId !== state.account?.id) {
    await selectThread(id, false);
  }
  const sourceId = item?.sourceId || id;
  const priority = !(item?.focused ?? state.currentConversation?.thread.focused);
  await call("set_local_priority", {id: sourceId, priority});
  conversationCache.clear();
  state.readerVersion = null;
  await loadThreads();
  toast(priority ? "Dodano do priorytetowych" : "Usunięto z priorytetowych");
}

async function readerAction(action, thread) {
  if (thread.id.startsWith("gmail-") && ["archive", "delete"].includes(action)) {
    toast("Otwórz folder pocztowy, aby przenieść lub usunąć wiadomość.", "error");
    return;
  }
  if (action === "remind") {
    openReminder(thread.id);
    return;
  }
  if (action === "priority") {
    await setThreadPriority(thread.id);
    return;
  }
  if (["reply", "reply-all", "forward"].includes(action)) {
    const messages = state.currentConversation?.messages || [];
    const latest = messages.find((message) => message.id === `${thread.id}-message`) ||
      messages[messages.length - 1];
    const addresses = (value) =>
        String(value || "").match(/[A-Z0-9._%+-]+@[A-Z0-9.-]+\.[A-Z]{2,}/ig) || [];
    const ownEmail = (state.ownEmail || "alex@northstar.example").toLowerCase();
    const sentByMe = latest?.senderEmail?.toLowerCase() === ownEmail;
    let recipient = sentByMe
      ? addresses(latest?.to).join(", ")
      : latest?.senderEmail || thread.sender_email;
    if (action === "forward") {
      recipient = "";
    }
    let copies = "";
    if (action === "reply-all") {
      const primary = new Set(addresses(recipient).map((email) => email.toLowerCase()));
      const candidates = [...addresses(latest?.to), ...addresses(latest?.cc)];
      const unique = new Map();
      for (const email of candidates) {
        const key = email.toLowerCase();
        if (key !== ownEmail && !primary.has(key)) unique.set(key, email);
      }
      copies = [...unique.values()].join(", ");
    }
    const baseSubject = String(thread.subject || "").replace(/^((re|fwd?|odp|pd):\s*)+/i, "");
    const subject = action === "forward" ? `Fwd: ${baseSubject}` : `Re: ${baseSubject}`;
    const latestBody = latest ? htmlToPlain(latest.bodyHtml) : thread.preview;
    const quote = action === "forward" ?
        `\n\n— Przekazana wiadomość —\nOd: ${latest?.sender || thread.sender}\nTemat: ${
            thread.subject}\n\n${latestBody}` :
        `\n\n\nW dniu ${formatLongDate(latest?.receivedAt || thread.received_at)} ${
            latest?.sender || thread.sender} napisał(a):\n${
            latestBody.split("\n").map((line) => `> ${line}`).join("\n")}`;
    openComposer({
      to: recipient,
      cc: copies,
      subject,
      body: quote,
      senderAccountId: state.account?.id,
      replyToId: action === "forward" ? null : thread.id,
    });
    return;
  }
  if (action === "archive" || action === "delete") {
    if (action === "delete" && thread.folder === "deleted") {
      if (!await confirmTrashDeletion(thread.message_count)) return;
      await call("delete_permanently", {id: thread.id});
      toast("Wiadomość usunięta z Kosza");
      await syncFolderCounts();
      await loadThreads(false);
      return;
    }
    const folder = action === "archive" ? "archive" : "deleted";
    const operation = await call("move_thread_undoable", {id: thread.id, folder});
    const message = action === "archive" ? "Przeniesiono do archiwum" : "Przeniesiono do kosza";
    showMoveUndo(message, operation);
    await syncFolderCounts();
    await loadThreads(false);
    return;
  }
  if (action === "flag") {
    const flagged = await call("toggle_flag", {id: thread.id});
    const local = visibleThreadForSource(thread.id);
    if (local)
      local.flagged = flagged;
    renderThreads();
    if (state.currentConversation)
      state.currentConversation.thread.flagged = flagged;
    if (state.currentConversation)
      renderReader(state.currentConversation);
    toast(flagged ? "Wątek oznaczony flagą" : "Flaga została usunięta");
    return;
  }
  if (action === "mark-unread") {
    await call("set_read", {id: thread.id, unread: true});
    const local = visibleThreadForSource(thread.id);
    if (local)
      local.unread = true;
    renderThreads();
    await syncFolderCounts();
    toast("Oznaczono jako nieprzeczytane");
    return;
  }
  if (action === "toggle-expand") {
    const items = $$(".conversation-message", $("#reader-content"));
    const expand = items.some((item) => !item.open);
    items.forEach((item) => {
      item.open = expand;
    });
  }
}

function confirmTrashDeletion(messageCount = 1, multipleThreads = false) {
  const scrim = $("#trash-confirm-scrim");
  $(".trash-confirm-text").textContent = multipleThreads
    ? `Konwersacje w Koszu (${messageCount}) zostaną trwale usunięte. Tej operacji nie można cofnąć.`
    : messageCount > 1
    ? `Wiadomości rozmowy w Koszu (${messageCount}) zostaną trwale usunięte z serwera.`
    : "Wiadomość zostanie usunięta z Kosza na serwerze. Tej operacji nie można cofnąć.";
  scrim.classList.remove("hidden");
  $("#trash-cancel").focus();
  return new Promise((resolve) => {
    const finish = (confirmed) => {
      scrim.classList.add("hidden");
      $("#trash-cancel").removeEventListener("click", cancel);
      $("#trash-confirm").removeEventListener("click", confirm);
      scrim.removeEventListener("cancel-trash", cancel);
      resolve(confirmed);
    };
    const cancel = () => finish(false);
    const confirm = () => finish(true);
    $("#trash-cancel").addEventListener("click", cancel);
    $("#trash-confirm").addEventListener("click", confirm);
    scrim.addEventListener("cancel-trash", cancel);
  });
}

function closeSenderOptions() {
  $("#compose-from-options").classList.add("hidden");
  $("#compose-from").setAttribute("aria-expanded", "false");
}

function renderSenderOptions() {
  const button = $("#compose-from");
  const options = $("#compose-from-options");
  const selectedId = state.composer?.senderAccountId;
  const selected = state.savedAccounts.find((account) => account.id === selectedId);
  button.textContent = selected?.email || "Brak konta";
  options.replaceChildren();
  for (const account of state.savedAccounts) {
    const option = document.createElement("button");
    option.type = "button";
    option.textContent = account.email;
    option.setAttribute("aria-pressed", String(account.id === selectedId));
    option.disabled = Boolean(state.composer?.senderLocked && account.id !== selectedId);
    option.addEventListener("click", () => {
      if (!state.composer || button.disabled) return;
      if (state.composer.senderLocked && account.id !== selectedId) return;
      state.composer.senderAccountId = account.id;
      closeSenderOptions();
      renderSenderOptions();
      button.focus();
      refreshRecipientHistory();
    });
    options.append(option);
  }
  if (state.composer?.senderLocked) {
    const hint = document.createElement("p");
    hint.textContent = "Konto jest przypisane do zapisanego szkicu lub odpowiedzi.";
    options.append(hint);
  }
}

function lockSenderOptions(locked) {
  const button = $("#compose-from");
  if (state.composer) state.composer.senderLocked = locked;
  button.disabled = !state.savedAccounts.length;
  if (button.disabled) closeSenderOptions();
  button.title = locked
    ? "Konto szkicu lub odpowiedzi pozostaje przypisane do wiadomości."
    : "Wybierz konto nadawcy";
  renderSenderOptions();
}

function openComposer(values = {}) {
  const senderAccountId = values.senderAccountId ||
    (values.id || values.replyToId ? state.account?.id : state.defaultAccountId) ||
    state.account?.id || null;
  state.composer = {
    id: values.id || null,
    replyToId: values.replyToId || null,
    senderAccountId,
    files: values.files || [],
    queue: Promise.resolve(),
    timer: null,
    saved: values.id ? JSON.stringify({
      to: values.to || "",
      cc: values.cc || "",
      subject: values.subject || "",
      body: values.body || "",
      fileIds: (values.files || []).map((file) => file.id),
    }) : null,
  };
  closeSenderOptions();
  $("#schedule-panel").classList.add("hidden");
  $("#schedule-compose").classList.toggle("hidden", !state.online);
  renderSenderOptions();
  lockSenderOptions(Boolean(values.id || values.replyToId));
  $("#contact-suggestions").classList.add("hidden");
  $("#cc-suggestions").classList.add("hidden");
  $("#compose-to").value = values.to || "";
  $("#compose-cc").value = values.cc || "";
  $("#compose-subject").value = values.subject || "";
  $("#compose-body").value = values.body || "";
  let title = "Nowa wiadomość";
  if (values.id) title = "Edytuj szkic";
  else if (values.subject) title = "Odpowiedź";
  $("#compose-title").textContent = values.title || title;
  $(".compose-mode").textContent = state.online ? "Wysyłka SMTP" : "Lokalny tryb demo";
  $("#delete-draft").classList.toggle("hidden", !values.id);
  $("#compose-scrim").classList.remove("hidden");
  renderComposeFiles();
  refreshRecipientHistory();
  call("set_compose_active", {active: true}).catch(console.error);
  $("#compose-to").focus();
}

function closeComposer() {
  if (state.composer) window.clearTimeout(state.composer.timer);
  state.composer = null;
  closeSenderOptions();
  $("#compose-scrim .compose-window").classList.remove("drag-active");
  call("set_compose_active", {active: false}).catch(console.error);
  $("#compose-scrim").classList.add("hidden");
  $("#compose-form").reset();
}

function composeValues() {
  return {
    to: $("#compose-to").value.trim(),
    cc: $("#compose-cc").value.trim(),
    subject: $("#compose-subject").value.trim(),
    body: $("#compose-body").value,
  };
}

function persistDraft(composer) {
  const values = composeValues();
  const fileIds = composer.files.map((file) => file.id);
  const snapshot = JSON.stringify({...values, fileIds});
  composer.queue = composer.queue.catch(() => {}).then(async () => {
    if (snapshot === composer.saved) return;
    if (state.composer === composer) lockSenderOptions(true);
    composer.id = await call("save_draft", {
      id: composer.id,
      replyToId: composer.replyToId,
      senderAccountId: composer.senderAccountId,
      fileIds,
      ...values,
    });
    composer.saved = snapshot;
    $("#delete-draft").classList.remove("hidden");
  }).catch((error) => {
    if (state.composer === composer && !composer.id && !composer.replyToId) {
      lockSenderOptions(false);
    }
    throw error;
  });
  return composer.queue;
}

function renderComposeFiles() {
  const list = $("#compose-file-list");
  const files = state.composer?.files || [];
  const total = files.reduce((sum, file) => sum + file.sizeBytes, 0);
  const warning = $("#compose-file-warning");
  warning.classList.toggle("hidden", total < 15 * 1024 * 1024);
  warning.textContent = total >= 15 * 1024 * 1024
    ? `Po kodowaniu załączniki zajmą około ${formatBytes(Math.ceil(total * 1.37))}. ` +
      "Serwer poczty może odrzucić dużą wiadomość."
    : "";
  list.innerHTML = files.map((file) => `
    <div class="compose-file">
      <span>${safeText(file.filename)} · ${safeText(formatBytes(file.sizeBytes))}</span>
      <button type="button" class="text-button" data-remove-file="${safeText(file.id)}"
        aria-label="Usuń ${safeText(file.filename)}">×</button>
    </div>`).join("");
  $$("[data-remove-file]", list).forEach((button) => {
    button.addEventListener("click", () => {
      state.composer.files = state.composer.files.filter(
        (file) => file.id !== button.dataset.removeFile);
      renderComposeFiles();
      scheduleDraftSave();
    });
  });
}

async function addComposeFiles(files) {
  const composer = state.composer;
  const total = [...(composer?.files || []), ...files]
    .reduce((sum, file) => sum + file.sizeBytes, 0);
  if (!composer || composer.files.length + files.length > 20 || total > 20 * 1024 * 1024) {
    await call("discard_compose_files", {ids: files.map((file) => file.id)});
    if (composer) {
      toast("Limit wynosi 20 plików i 20 MiB łącznie.", "error");
    }
    return;
  }
  composer.files.push(...files);
  renderComposeFiles();
  try {
    await persistDraft(composer);
  } catch (error) {
    toast(`Nie udało się zapisać szkicu: ${errorText(error)}`, "error");
  }
}

function scheduleDraftSave() {
  const composer = state.composer;
  if (!composer) return;
  window.clearTimeout(composer.timer);
  composer.timer = window.setTimeout(() => {
    persistDraft(composer).catch((error) =>
      toast(`Nie udało się zapisać szkicu: ${errorText(error)}`, "error"));
  }, 800);
}

async function dismissComposer() {
  const composer = state.composer;
  if (!composer) return;
  window.clearTimeout(composer.timer);
  const values = composeValues();
  if (composer.id || composer.files.length || values.to || values.cc || values.subject || values.body) {
    try {
      await persistDraft(composer);
      await syncFolderCounts();
      if (state.folder === "drafts") await loadThreads(false);
    } catch (error) {
      toast(`Nie udało się zapisać szkicu: ${errorText(error)}`, "error");
      return;
    }
  }
  closeComposer();
}

async function removeDraft() {
  const composer = state.composer;
  if (!composer) return;
  window.clearTimeout(composer.timer);
  await composer.queue;
  if (composer.id) await call("delete_draft", {id: composer.id});
  closeComposer();
  await syncFolderCounts();
  if (state.folder === "drafts") await loadThreads(false);
  toast("Szkic przeniesiony do usuniętych");
}

async function openDraft(id) {
  const conversation = await call("get_thread", {id});
  if (!conversation) return;
  const message = normalizeMessage(conversation.messages.at(-1));
  const replyToId = await call("get_draft_reply", {id});
  const cc = await call("get_draft_cc", {id});
  const files = await call("get_draft_files", {id});
  openComposer({
    id,
    replyToId,
    files,
    to: message.to,
    cc,
    subject: conversation.thread.subject === "(bez tematu)" ? "" : conversation.thread.subject,
    body: htmlToPlain(message.bodyHtml),
  });
}

// Accepts "a@b.pl", "Name <a@b.pl>" and comma/semicolon separated lists.
function invalidRecipients(value) {
  return String(value || "")
      .split(/[;,]/)
      .map((part) => part.trim())
      .filter(Boolean)
      .filter((part) => !/^(?:[^<>@]*<)?[^\s@<>]+@[^\s@<>]+\.[^\s@<>]+>?$/.test(part));
}

async function submitCompose(event) {
  event.preventDefault();
  const to = $("#compose-to").value.trim();
  const cc = $("#compose-cc").value.trim();
  const subject = $("#compose-subject").value.trim();
  const body = $("#compose-body").value;
  const invalid = invalidRecipients(to);
  const invalidCc = invalidRecipients(cc);
  if (!to || invalid.length || invalidCc.length) {
    const invalidAddresses = [...invalid, ...invalidCc];
    toast(
        invalidAddresses.length
          ? `Niepoprawny adres: ${invalidAddresses.join(", ")}`
          : "Podaj adresata wiadomości.",
        "error");
    $(invalidCc.length ? "#compose-cc" : "#compose-to").focus();
    return;
  }
  const submit = $("#compose-form [type=submit]");
  if (submit.disabled)
    return;
  submit.disabled = true;
  try {
    const composer = state.composer;
    window.clearTimeout(composer?.timer);
    if (composer?.files.length) {
      await persistDraft(composer);
    }
    if (composer) await composer.queue;
    await call("send_demo_message", {
      draftId: composer?.id || null,
      replyToId: composer?.replyToId || null,
      senderAccountId: composer?.senderAccountId || null,
      fileIds: (composer?.files || []).map((file) => file.id),
      to,
      cc,
      subject,
      body,
    });
    closeComposer();
    toast(state.online ? "Wiadomość wysłana przez SMTP." :
        "Wiadomość zapisana lokalnie. Tryb demo nie wysyła jej do sieci.");
    await syncFolderCounts();
    if (state.folder === "sent")
      await loadThreads(false);
  } catch (error) {
    if (String(errorText(error)).startsWith("Wysłano")) {
      toast(errorText(error), "error");
      closeComposer();
      await syncFolderCounts();
    } else {
      toast(`Nie udało się zapisać wiadomości: ${errorText(error)}`, "error");
    }
  } finally {
    submit.disabled = false;
  }
}

async function scheduleCompose() {
  const composer = state.composer;
  const values = composeValues();
  const sendAt = Math.floor(new Date($("#schedule-time").value).getTime() / 1000);
  if (!composer?.senderAccountId || !values.to || invalidRecipients(values.to).length ||
      invalidRecipients(values.cc).length) {
    toast("Podaj poprawnego nadawcę i adresatów.", "error");
    return;
  }
  if (!Number.isFinite(sendAt) || sendAt <= Date.now() / 1000) {
    toast("Wybierz przyszłą datę i godzinę.", "error");
    return;
  }
  const button = $("#schedule-confirm");
  button.disabled = true;
  try {
    window.clearTimeout(composer.timer);
    await persistDraft(composer);
    await call("schedule_message", {
      request: {
        accountId: composer.senderAccountId,
        draftId: composer.id,
        replyToId: composer.replyToId,
        recipients: values.to,
        cc: values.cc,
        subject: values.subject,
        body: values.body,
        sendAt,
      },
    });
    closeComposer();
    toast("Wysyłka zaplanowana.");
    await syncFolderCounts();
  } catch (error) {
    toast(`Nie udało się zaplanować wysyłki: ${errorText(error)}`, "error");
  } finally {
    button.disabled = false;
  }
}

async function renderScheduledMessages() {
  const list = $("#scheduled-list");
  if (!list) return;
  try {
    const messages = await call("list_scheduled_messages");
    if (!list.isConnected) return;
    list.replaceChildren();
    if (!messages.length) {
      list.textContent = "Brak zaplanowanych wiadomości.";
      return;
    }
    for (const message of messages) {
      const row = document.createElement("div");
      row.className = "settings-row";
      const description = document.createElement("span");
      const date = new Date(message.sendAt * 1000).toLocaleString("pl-PL");
      description.textContent = `${date} · ${message.subject || "(bez tematu)"} · ` +
        (message.status === "review" ? "Wymaga sprawdzenia folderu Wysłane" : message.status);
      const cancel = document.createElement("button");
      cancel.type = "button";
      cancel.className = "text-button";
      cancel.textContent = "Anuluj";
      cancel.addEventListener("click", async () => {
        try {
          await call("cancel_scheduled_message", {id: message.id});
          await renderScheduledMessages();
          toast("Anulowano kolejkę. Szkic pozostał zapisany.");
        } catch (error) {
          toast(errorText(error), "error");
        }
      });
      row.append(description, cancel);
      list.append(row);
    }
  } catch (error) {
    list.textContent = errorText(error);
  }
}

async function saveDraft() {
  try {
    const composer = state.composer;
    if (!composer) return;
    window.clearTimeout(composer.timer);
    await persistDraft(composer);
    closeComposer();
    await syncFolderCounts();
    if (state.folder === "drafts")
      await loadThreads(false);
    toast("Szkic zapisany na tym urządzeniu");
  } catch (error) {
    toast(`Nie udało się zapisać szkicu: ${errorText(error)}`, "error");
  }
}

function setView(view) {
  state.view = view;
  rememberView();
  $$(".rail-button[data-view]")
      .forEach((button) => button.classList.toggle("active", button.dataset.view === view));
  const mailView = view === "mail";
  $("#folder-pane").classList.toggle("hidden", !mailView);
  $("#mail-list-pane").classList.toggle("hidden", !mailView);
  $("#reader-pane").classList.toggle("hidden", !mailView);
  $("#calendar-pane").classList.toggle("hidden", view !== "calendar");
  $("#utility-pane").classList.toggle("hidden", view !== "contacts" && view !== "settings");
  if (view === "calendar")
    renderCalendar();
  if (view === "contacts")
    renderContacts();
  if (view === "settings") {
    renderSettings();
    loadBackgroundPreferences();
  }
  if (mailView && mailViewDirty) {
    mailViewDirty = false;
    loadThreads().catch(console.warn);
  }
}

async function loadBackgroundPreferences() {
  if (state.backgroundPreferences) return;
  try {
    state.backgroundPreferences = await call("get_background_preferences");
    if (state.view === "settings") renderSettings();
  } catch (error) {
    console.warn("Nie udało się odczytać ustawień pracy w tle:", error);
  }
}

async function updateBackgroundPreferences() {
  const preferences = {
    keepRunning: $("#background-keep-running").checked,
    saveMemory: $("#background-save-memory").checked,
    autostart: $("#background-autostart").checked,
  };
  const controls = $$(".background-preference");
  controls.forEach((control) => { control.disabled = true; });
  try {
    await call("set_background_preferences", {preferences});
    state.backgroundPreferences = preferences;
  } catch (error) {
    toast(`Nie udało się zapisać ustawień pracy w tle: ${errorText(error)}`, "error");
  } finally {
    if (state.view === "settings") renderSettings();
  }
}

function renderSettings() {
  const themeOptions =
      [
        ["light", "Jasny"],
        ["dark", "Ciemny"],
        ["system", "Systemowy"],
      ]
          .map(([id, label]) => {
            const selected = state.themePreference === id;
            const activeClass = selected ? "active" : "";

            return `
      <button
        role="radio"
        aria-checked="${selected}"
        class="${activeClass}"
        data-theme-choice="${id}"
      >${label}</button>
    `;
          })
          .join("");
  const densityOptions =
      [
        ["comfortable", "Wygodna"],
        ["compact", "Kompaktowa"],
      ]
          .map(([id, label]) => {
            const selected = state.density === id;
            const activeClass = selected ? "active" : "";

            return `
      <button
        role="radio"
        aria-checked="${selected}"
        class="${activeClass}"
        data-density-choice="${id}"
      >${label}</button>
    `;
          })
          .join("");
  const preferences = state.syncStatus?.preferences || {
    enabled: true,
    notifications: true,
    intervalSeconds: 120,
  };
  const background = state.backgroundPreferences || {
    keepRunning: true,
    saveMemory: true,
    autostart: false,
  };
  const intervalOptions = [60, 120, 300, 600, 1800, 3600]
    .map((seconds) => {
      const selected = seconds === preferences.intervalSeconds ? "selected" : "";
      return `<option value="${seconds}" ${selected}>${seconds / 60} min</option>`;
    })
    .join("");
  const lastSync = state.syncStatus?.lastSuccess
    ? new Date(state.syncStatus.lastSuccess).toLocaleString("pl-PL")
    : "Brak";

  $("#utility-pane").innerHTML = `
    <div class="utility-head">
      <span class="eyebrow">PREFERENCJE</span>
      <h1>Ustawienia</h1>
      <p>Wygląd i konta w Goshawk — natywnym kliencie poczty i kalendarza.</p>
    </div>
    <div class="utility-grid">
      <article class="utility-card" id="mail-rules-card">
        <div class="card-icon">≡</div>
        <h3>Reguły poczty</h3>
        <p>Automatycznie przenoś nowe rozmowy z Odebranych na tym koncie.</p>
        <form id="mail-rule-form" class="mail-rule-form">
          <label>Warunek
            <select id="mail-rule-field">
              <option value="sender">Adres nadawcy zawiera</option>
              <option value="subject">Temat zawiera</option>
            </select>
          </label>
          <label>Tekst
            <input id="mail-rule-contains" required maxlength="200" placeholder="np. faktura">
          </label>
          <label>Przenieś do
            <select id="mail-rule-destination">
              <option value="archive">Archiwum</option>
              <option value="junk">Niechciane</option>
            </select>
          </label>
          <button class="primary-button" type="submit">Dodaj regułę</button>
        </form>
        <div id="mail-rule-list" aria-live="polite"></div>
      </article>
      <article class="utility-card">
        <div class="card-icon">◐</div>
        <h3>Wygląd</h3>
        <p>Wybierz motyw dopasowany do pulpitu Linux.</p>
        <div class="settings-row">
          <span>Motyw</span>
          <div class="segmented" role="radiogroup" aria-label="Motyw">
            ${themeOptions}
          </div>
        </div>
        <div class="settings-row">
          <span>Gęstość listy</span>
          <div class="segmented" role="radiogroup" aria-label="Gęstość listy">
            ${densityOptions}
          </div>
        </div>
        <div class="settings-row">
          <span>Skróty</span>
          <span>Ctrl+N · R · U · Delete · / · ↑↓</span>
        </div>
      </article>
      <article class="utility-card">
        <div class="card-icon">↻</div>
        <h3>Synchronizacja</h3>
        <p>Automatyczne odświeżanie wszystkich kont IMAP w tle.</p>
        <label class="settings-row">
          <span>Synchronizacja automatyczna</span>
          <input type="checkbox" id="auto-sync-enabled" ${preferences.enabled ? "checked" : ""}>
        </label>
        <label class="settings-row">
          <span>Powiadomienia o poczcie</span>
          <input type="checkbox" id="sync-notifications" ${preferences.notifications ? "checked" : ""}>
        </label>
        <label class="settings-row">
          <span>Odstęp</span>
          <select id="sync-interval">${intervalOptions}</select>
        </label>
        <div class="settings-row">
          <span>Ostatnia synchronizacja</span>
          <span id="last-sync-value">${safeText(lastSync)}</span>
        </div>
        <div class="settings-row">
          <span>Połączenie na żywo</span>
          <span id="live-connection-status">${liveConnectionLabel(state.syncStatus?.pushState)}</span>
        </div>
        ${state.online ? `<button class="text-button" id="settings-check-connection">
          Sprawdź odbieranie i wysyłanie
        </button><p id="settings-connection-result" role="status"></p>` : ""}
        <details id="sync-diagnostics" ${state.syncStatus?.error ? "" : "hidden"}>
          <summary>Szczegóły techniczne</summary>
          <pre id="sync-diagnostics-text">${safeText(state.syncStatus?.error || "")}</pre>
        </details>
      </article>
      <article class="utility-card">
        <div class="card-icon">◫</div>
        <h3>Praca w tle</h3>
        <label class="settings-row">
          <span>Kontynuuj po minimalizacji</span>
          <input class="background-preference" type="checkbox" id="background-keep-running"
            ${background.keepRunning ? "checked" : ""} ${state.backgroundPreferences ? "" : "disabled"}>
        </label>
        <label class="settings-row">
          <span>Oszczędzaj pamięć po minimalizacji</span>
          <input class="background-preference" type="checkbox" id="background-save-memory"
            ${background.saveMemory ? "checked" : ""} ${state.backgroundPreferences ? "" : "disabled"}>
        </label>
        <label class="settings-row">
          <span>Uruchamiaj synchronizację po zalogowaniu</span>
          <input class="background-preference" type="checkbox" id="background-autostart"
            ${background.autostart ? "checked" : ""} ${state.backgroundPreferences ? "" : "disabled"}>
        </label>
        <p>Otwarte okno pisania pozostaje w pamięci, aby zachować niezapisany tekst.</p>
      </article>
      <article class="utility-card">
        <h3>Zaplanowane wysyłki</h3>
        <p>Wysyłka działa, gdy Goshawk lub jego proces w tle jest uruchomiony.</p>
        <div id="scheduled-list" role="status">Wczytywanie…</div>
      </article>
      <article class="utility-card">
        <div class="card-icon">⌁</div>
        <h3>Konta i dostawcy</h3>
        <p>
          Wiadomości są przechowywane w lokalnej bazie SQLite z indeksem wyszukiwania FTS5.
        </p>
        <div class="settings-row">
          <span>Aktywne konto</span>
          <span>${state.online ? "IMAP / SMTP" : "Tryb demo · offline"}</span>
        </div>
        <div class="settings-row">
          <span>OAuth PKCE</span>
        </div>
        <div class="settings-row">
          <span>IMAP / SMTP</span>
          <button class="text-button" id="settings-accounts">Zarządzaj kontami</button>
        </div>
      </article>
      <article class="utility-card">
        <div class="card-icon">▣</div>
        <h3>Prywatność wiadomości</h3>
        <p>
          Panel czytania dopuszcza tylko bezpieczne znaczniki tekstowe. Obrazy zdalne i
          trackery są blokowane przez sanitizację i CSP. Linki z wiadomości nie otwierają
          się w oknie aplikacji — adres jest pokazywany i kopiowany do schowka.
        </p>
      </article>
    </div>`;
  $("#settings-accounts").addEventListener("click", showAccountDialog);
  renderScheduledMessages();
  $("#settings-check-connection")?.addEventListener("click", async (event) => {
    const button = event.currentTarget;
    const result = $("#settings-connection-result");
    button.disabled = true;
    result.textContent = "Sprawdzanie…";
    try {
      const status = await call("check_account_connection", {id: state.account.id});
      result.textContent = `Odbieranie: ${status.imap ? "działa" : "problem"} · ` +
        `Wysyłanie: ${status.smtp ? "działa" : "problem"}`;
    } catch (error) {
      result.textContent = friendlySyncError(error);
    } finally {
      button.disabled = false;
    }
  });
  bindMailRules();
  $$("#auto-sync-enabled, #sync-notifications, #sync-interval")
    .forEach((control) => control.addEventListener("change", updateSyncPreferences));
  $$(".background-preference")
    .forEach((control) => control.addEventListener("change", updateBackgroundPreferences));
  $$("[data-theme-choice]", $("#utility-pane"))
      .forEach((button) => button.addEventListener("click", () => {
        setTheme(button.dataset.themeChoice);
        renderSettings();
      }));
  $$("[data-density-choice]", $("#utility-pane"))
      .forEach((button) => button.addEventListener("click", () => {
        setDensity(button.dataset.densityChoice);
        renderSettings();
      }));
}

function bindMailRules() {
  const form = $("#mail-rule-form");
  const list = $("#mail-rule-list");
  if (!form || !list) return;

  async function reload() {
    try {
      const rules = await call("list_mail_rules");
      if (!list.isConnected) return;
      list.replaceChildren();
      if (!rules.length) list.textContent = "Brak reguł na tym koncie.";
      for (const rule of rules) {
        const row = document.createElement("div");
        row.className = "mail-rule-row";
        const label = document.createElement("label");
        const enabled = document.createElement("input");
        enabled.type = "checkbox";
        enabled.checked = rule.enabled;
        const description = document.createElement("span");
        const field = rule.field === "sender" ? "Nadawca" : "Temat";
        const destination = rule.destination === "archive" ? "Archiwum" : "Niechciane";
        description.textContent = `${field}: ${rule.contains} → ${destination}`;
        label.append(enabled, description);
        enabled.addEventListener("change", async () => {
          try {
            await call("save_mail_rule", {rule: {...rule, enabled: enabled.checked}});
          } catch (error) {
            enabled.checked = !enabled.checked;
            toast(errorText(error), "error");
          }
        });
        const remove = document.createElement("button");
        remove.type = "button";
        remove.className = "text-button";
        remove.textContent = "Usuń";
        remove.addEventListener("click", async () => {
          try {
            await call("delete_mail_rule", {id: rule.id});
            await reload();
          } catch (error) {
            toast(errorText(error), "error");
          }
        });
        row.append(label, remove);
        list.append(row);
      }
    } catch (error) {
      list.textContent = "Reguły wymagają aktywnego konta pocztowego.";
      form.querySelector("button").disabled = true;
    }
  }

  form.addEventListener("submit", async (event) => {
    event.preventDefault();
    try {
      await call("save_mail_rule", {
        rule: {
          id: "",
          field: $("#mail-rule-field").value,
          contains: $("#mail-rule-contains").value,
          destination: $("#mail-rule-destination").value,
          enabled: true,
        },
      });
      form.reset();
      await reload();
    } catch (error) {
      toast(errorText(error), "error");
    }
  });
  reload();
}

function monthDay(date) {
  return new Intl.DateTimeFormat("pl-PL", {day: "numeric", month: "long"}).format(date);
}

function calendarDates() {
  if (state.calendarMode === "day")
    return [new Date(
        state.calendarCursor.getFullYear(),
        state.calendarCursor.getMonth(),
        state.calendarCursor.getDate())];
  if (state.calendarMode === "month") {
    const first = new Date(state.calendarCursor.getFullYear(), state.calendarCursor.getMonth(), 1);
    const gridStart = mondayOf(first);
    const last =
        new Date(state.calendarCursor.getFullYear(), state.calendarCursor.getMonth() + 1, 0);
    const dayCount = Math.ceil((last.getTime() - gridStart.getTime()) / 86400000) + 1;
    const gridCount = Math.ceil(dayCount / 7) * 7;
    return Array.from({length: gridCount}, (_, index) => shiftDate(gridStart, index));
  }
  const monday = mondayOf(state.calendarCursor);
  return Array.from({length: 7}, (_, index) => shiftDate(monday, index));
}

async function renderCalendar() {
  const dates = calendarDates();
  const start = dates[0];
  const end = dates[dates.length - 1];
  const sameMonth = start.getMonth() === end.getMonth();
  let title = "Ten tydzień";
  if (state.calendarMode === "day") {
    title = new Intl.DateTimeFormat("pl-PL", {weekday: "long", day: "numeric", month: "long"})
                .format(start);
  } else if (state.calendarMode === "month") {
    title = new Intl.DateTimeFormat("pl-PL", {month: "long", year: "numeric"})
                .format(state.calendarCursor);
  }
  $("#calendar-title").textContent = title;

  let range;
  if (sameMonth) {
    const formattedMonth =
        new Intl.DateTimeFormat("pl-PL", {month: "long", year: "numeric"}).format(end);
    range = `${start.getDate()}–${end.getDate()} ${formattedMonth}`;
  } else {
    range = `${monthDay(start)} – ${monthDay(end)} ${end.getFullYear()}`;
  }
  $("#calendar-range").textContent = range;
  $("#new-event-button").classList.toggle("hidden", state.online && !state.googleServicesAvailable);
  const notice = $("#calendar-google-notice");
  notice.classList.toggle("hidden", !state.googleServicesAvailable);
  notice.replaceChildren();
  if (state.googleServicesAvailable) notice.append(googleServiceNotice("calendar"));
  if (state.online && !state.googleServicesAvailable) {
    state.events = [];
    $("#calendar-board").innerHTML = `
      <div class="empty-service-state" role="status">
        <h3>Brak zsynchronizowanych wydarzeń</h3>
        <p>To konto jest połączone przez IMAP/SMTP. Synchronizacja kalendarza
          wymaga osobnego dostawcy, np. CalDAV.</p>
      </div>`;
    return;
  }
  const modeClass = state.calendarMode === "day" ? "day-mode" : "";
  const labels = dates
                     .map(
                         (date) => `<div class="day-head ${
                             dateIso(date) === dateIso(new Date()) ? "today" : ""}"><span>${
                             new Intl.DateTimeFormat("pl-PL", {weekday: "short"})
                                 .format(date)
                                 .replace(".", "")}</span><strong>${date.getDate()}</strong></div>`)
                     .join("");
  const headers = `<div class="calendar-days-header ${modeClass}"><div></div>${labels}</div>`;
  const calendarStart = dateIso(start);
  const days = dates.length;
  try {
    state.events = await call("list_events", {start: calendarStart, days});
  } catch (error) {
    state.events = [];  // never draw events from the previously shown range
    toast(`Nie udało się pobrać wydarzeń: ${errorText(error)}`, "error");
  }
  // Working hours 8–18 by default; widen the grid so early or late events
  // are never silently hidden.
  // An event that ends on a later day (or exactly at midnight) stretches to
  // the end of the grid instead of pulling the grid start back to 00:00.
  const eventHours =
      state.events
          .filter((event) => !event.all_day)
          .flatMap((event) => {
            const startHour = Math.floor(minutesOf(event.starts_at) / 60);
            const sameDay =
                String(event.ends_at).slice(0, 10) === String(event.starts_at).slice(0, 10);
            const endHour = sameDay ? Math.ceil(minutesOf(event.ends_at) / 60) - 1 : 23;
            return [startHour, Math.max(startHour, endHour)];
          })
          .filter(Number.isFinite);
  const firstHour = Math.max(0, Math.min(8, ...eventHours));
  const lastHour = Math.min(23, Math.max(18, ...eventHours));
  const grid = [];
  for (let hour = firstHour; hour <= lastHour; hour += 1) {
    const row = hour - firstHour + 1;
    grid.push(`<div class="time-label" style="grid-column:1;grid-row:${row}">${
        String(hour).padStart(2, "0")}:00</div>`);
    dates.forEach((date, index) => {
      grid.push(`<div class="calendar-cell ${
          hour < 8 || hour > 17 ? "off-hours" : ""}" data-date="${dateIso(date)}" data-hour="${
          hour}" style="grid-column:${index + 2};grid-row:${row}"></div>`);
    });
  }
  if (state.calendarMode === "month") {
    const weekdays = ["Pon", "Wt", "Śr", "Czw", "Pt", "Sob", "Niedz"];
    const eventsByDate = new Map();
    state.events.forEach((event) => {
      const date = event.starts_at.slice(0, 10);
      if (!eventsByDate.has(date))
        eventsByDate.set(date, []);
      eventsByDate.get(date).push(event);
    });
    const monthStart =
        new Date(state.calendarCursor.getFullYear(), state.calendarCursor.getMonth(), 1);
    const monthDays =
        dates
            .map((date) => {
              const iso = dateIso(date);
              const dayEvents = eventsByDate.get(iso) || [];
              const items =
                  dayEvents.slice(0, 3)
                      .map((event) => {
                        const eventTime = event.all_day ? "Cały dzień" : event.starts_at.slice(11, 16);
                        const eventStatus = safeText(event.rsvp_status || "own");
                        const eventTitle = safeText(event.title);
                        const eventId = safeText(event.id);
                        const eventColor = safeColor(event.color);
                        const tooltip = safeText(
                            `${eventTime} ${event.title} · ${rsvpLabel(event.rsvp_status)}`);
                        const recurrenceBadge = event.recurrence_rule ?
                            ' <span class="event-glyph" title="Powtarza się">↻</span>' :
                            "";

                        return `
                  <button
                    class="month-event rsvp-${eventStatus}"
                    data-event-id="${eventId}"
                    title="${tooltip}"
                    style="--event-color: ${eventColor}"
                  >
                    <span class="month-event-time">${safeText(eventTime)}</span>
                    ${eventTitle}${recurrenceBadge}
                  </button>`;
                      })
                      .join("");
              const remainingCount = dayEvents.length - 3;
              const more = remainingCount > 0 ?
                  `<span class="month-more">+${remainingCount} więcej</span>` :
                  "";
              const monthClass =
                  date.getMonth() === monthStart.getMonth() ? "in-month" : "out-month";
              const todayClass = iso === dateIso(new Date()) ? "today" : "";

              return `
                <div class="month-day ${monthClass} ${todayClass}" data-date="${iso}">
                  <button class="month-day-number" data-create-date="${iso}">
                    ${date.getDate()}
                  </button>
                  <div class="month-events">${items}${more}</div>
                </div>`;
            })
            .join("");
    const weekdayMarkup = weekdays.map((day) => `<span>${day}</span>`).join("");
    $("#calendar-board").innerHTML = `
      <div class="month-weekdays">${weekdayMarkup}</div>
      <div class="month-grid">${monthDays}</div>
      <div class="calendar-hint">
        Wybierz dzień, aby dodać wydarzenie. Wybierz wpis, aby zobaczyć RSVP i szczegóły.
      </div>`;
    $$("[data-create-date]", $("#calendar-board"))
        .forEach(
            (button) => button.addEventListener(
                "click", () => openEventForm(button.dataset.createDate, "10:00")));
    $$(".month-event", $("#calendar-board"))
        .forEach((button) => button.addEventListener("click", (event) => {
          event.stopPropagation();
          const eventItem = state.events.find((item) => item.id === button.dataset.eventId);
          if (eventItem)
            openEventDetails(eventItem);
        }));
    $$(".month-day", $("#calendar-board"))
        .forEach(
            (day) =>
                day.addEventListener("dblclick", () => openEventForm(day.dataset.date, "10:00")));
    bindCalendarDrag();
    return;
  }
  state.events.forEach((event) => {
    if (event.all_day) return;
    const eventDate = event.starts_at.slice(0, 10);
    const dayIndex = dates.findIndex((date) => dateIso(date) === eventDate);
    if (dayIndex < 0)
      return;
    const startMinutes = minutesOf(event.starts_at);
    const endsSameDay = String(event.ends_at).slice(0, 10) === eventDate;
    const endMinutes = endsSameDay ?
        Math.max(startMinutes, minutesOf(event.ends_at) || startMinutes) :
        (lastHour + 1) * 60;
    const duration = Math.max(30, endMinutes - startMinutes);
    const top = ((startMinutes - firstHour * 60) / 60) * HOUR_HEIGHT + 2;
    const height = Math.max(30, (duration / 60) * HOUR_HEIGHT - 4);
    const status = event.rsvp_status || "own";
    const badges = [];
    if (event.rsvp_status === "needs-action")
      badges.push('<em class="event-badge rsvp">Odpowiedz</em>');
    if (event.rsvp_status === "tentative")
      badges.push('<em class="event-badge">Może</em>');
    if (event.rsvp_status === "declined")
      badges.push('<em class="event-badge">Odrzucone</em>');
    if (event.recurrence_rule) {
      const recurrence = safeText(recurrenceLabel(event.recurrence_rule));
      badges.push(`<em class="event-badge" title="${recurrence}">↻</em>`);
    }
    if (event.reminder_minutes != null) {
      const reminder = safeText(event.reminder_minutes);
      badges.push(
          `<em class="event-badge" title="Przypomnienie ${reminder} min wcześniej">`,
          `🔔 ${reminder}′</em>`);
    }

    const eventTitle = safeText(event.title);
    const eventLocation = event.location ? ` · ${safeText(event.location)}` : "";
    const eventRange =
        `${safeText(event.starts_at.slice(11, 16))}–${safeText(event.ends_at.slice(11, 16))}`;
    const eventTooltip = safeText(`${event.title} · ${rsvpLabel(event.rsvp_status)}`);
    const eventHeightClass = height < 46 ? "short" : "";
    const eventColor = safeColor(event.color);
    const eventMarkup = `
      <article
        class="calendar-event rsvp-${safeText(status)} ${eventHeightClass}"
        data-event-id="${safeText(event.id)}"
        tabindex="0"
        role="button"
        title="${eventTooltip}"
        style="grid-column: ${dayIndex + 2} / span 1; grid-row: 1 / -1;
          top: ${top}px; height: ${height}px; --event-color: ${eventColor}"
      >
        <strong>${eventTitle}</strong>
        <span>${eventRange}${eventLocation}</span>
        <div class="event-badges">${badges.join("")}</div>
      </article>`;
    grid.push(eventMarkup);
  });
  const now = new Date();
  const todayIndex = dates.findIndex((date) => dateIso(date) === dateIso(now));
  const nowMinutes = now.getHours() * 60 + now.getMinutes();
  if (todayIndex >= 0 && nowMinutes >= firstHour * 60 && nowMinutes < (lastHour + 1) * 60) {
    grid.push(`<div class="now-line" aria-hidden="true" style="grid-column:${
        todayIndex + 2} / span 1;grid-row:1 / -1;top:${
        ((nowMinutes - firstHour * 60) / 60) * HOUR_HEIGHT}px"></div>`);
  }
  const calendarMarkup = [
    '<div class="calendar-grid-scroll">',
    headers,
    '<div class="calendar-all-day">',
    state.events.filter((event) => event.all_day).map((event) =>
      `<button class="all-day-event" data-event-id="${safeText(event.id)}" type="button">
         ${safeText(monthDay(parseEventDate(event.starts_at.slice(0, 10))))} ·
         Cały dzień · ${safeText(event.title)}
       </button>`).join(""),
    '</div>',
    '<div class="calendar-grid ' + modeClass + '"',
    '  style="grid-template-rows: repeat(',
    (lastHour - firstHour + 1) + ', ' + HOUR_HEIGHT + 'px)">',
    grid.join(""),
    '</div>',
    '</div>',
    '<div class="calendar-hint">',
    '<span>Kliknij wolne pole, aby utworzyć wydarzenie.</span>',
    '<span class="legend">',
    '<i class="legend-swatch needs"></i>czeka na RSVP',
    '<i class="legend-swatch tentative"></i>wstępnie',
    '<i class="legend-swatch declined"></i>odrzucone · ↻ powtarzanie · 🔔 przypomnienie',
    '</span>',
    '</div>',
  ].join("");
  $("#calendar-board").innerHTML = calendarMarkup;
  const scroller = $(".calendar-grid-scroll", $("#calendar-board"));
  if (scroller)
    scroller.scrollTop = Math.max(
        0, (Math.min(8, todayIndex >= 0 ? now.getHours() - 1 : 8) - firstHour) * HOUR_HEIGHT);
  $$(".calendar-cell", $("#calendar-board"))
      .forEach((cell) => cell.addEventListener("click", () => {
        openEventForm(cell.dataset.date, `${String(cell.dataset.hour).padStart(2, "0")}:00`);
      }));
  $$(".calendar-event, .all-day-event", $("#calendar-board")).forEach((card) => {
    const open = () => {
      const eventItem = state.events.find((item) => item.id === card.dataset.eventId);
      if (eventItem)
        openEventDetails(eventItem);
    };
    card.addEventListener("click", open);
    card.addEventListener("keydown", (event) => {
      if (event.key === "Enter" || event.key === " ") {
        event.preventDefault();
        open();
      }
    });
  });
  bindCalendarDrag();
}

function bindCalendarDrag() {
  let dragged = null;
  $$(".calendar-event, .month-event, .all-day-event", $("#calendar-board")).forEach((card) => {
    const item = state.events.find((event) => event.id === card.dataset.eventId);
    if (!item?.id.startsWith("google:") || item.rsvp_status !== "own") return;
    card.draggable = true;
    card.addEventListener("dragstart", (event) => {
      dragged = item;
      event.dataTransfer.effectAllowed = "move";
      event.dataTransfer.setData("text/plain", item.id);
    });
    card.addEventListener("dragend", () => { dragged = null; });
  });
  $$(".calendar-cell, .month-day", $("#calendar-board")).forEach((target) => {
    target.addEventListener("dragover", (event) => {
      if (!dragged) return;
      event.preventDefault();
      event.dataTransfer.dropEffect = "move";
    });
    target.addEventListener("drop", async (event) => {
      if (!dragged) return;
      event.preventDefault();
      const item = dragged;
      dragged = null;
      const day = target.dataset.date;
      const originalStart = new Date(item.starts_at);
      const originalEnd = new Date(item.ends_at);
      const start = parseEventDate(day);
      if (!start) return;
      if (!item.all_day) {
        start.setHours(
          target.dataset.hour == null ? originalStart.getHours() : Number(target.dataset.hour),
          target.dataset.hour == null ? originalStart.getMinutes() : 0,
          0, 0,
        );
      }
      const end = item.all_day
        ? shiftDate(start, Math.round((originalEnd - originalStart) / 86400000))
        : new Date(start.getTime() + originalEnd.getTime() - originalStart.getTime());
      try {
        await call("update_google_event", {
          id: item.id,
          title: item.title,
          startsAt: localEventTimestamp(start),
          endsAt: localEventTimestamp(end),
          allDay: Boolean(item.all_day),
          location: item.location || "",
          description: item.description || "",
          recurrenceRule: item.recurrence_rule || "",
          reminderMinutes: item.reminder_minutes ?? null,
        });
        await renderCalendar();
        toast("Przeniesiono wydarzenie.");
      } catch (error) {
        toast(`Nie udało się przenieść wydarzenia: ${errorText(error)}`, "error");
      }
    });
  });
}

const HOUR_HEIGHT = 56;

function minutesOf(value) {
  const [hours, minutes] = String(value || "").slice(11, 16).split(":").map(Number);
  return Number.isFinite(hours) && Number.isFinite(minutes) ? hours * 60 + minutes : NaN;
}

// Human-readable summary of the RRULE metadata. The rule itself is only stored
// Occurrences are not expanded yet.
function recurrenceLabel(rule) {
  if (!rule)
    return "Nie powtarza się";
  const parts = Object.fromEntries(String(rule).split(";").map((part) => part.split("=")));
  const base =
      ({DAILY: "Codziennie",
        WEEKLY: "Co tydzień",
        MONTHLY: "Co miesiąc",
        YEARLY: "Co roku"})[parts.FREQ];
  if (!base)
    return rule;
  const interval = Number(parts.INTERVAL) > 1 ? ` (co ${parts.INTERVAL})` : "";
  const dayNames = {MO: "pon", TU: "wt", WE: "śr", TH: "czw", FR: "pt", SA: "sob", SU: "niedz"};
  const byDay = parts.BYDAY ?
      ` · ${parts.BYDAY.split(",").map((day) => dayNames[day] || day).join(", ")}` :
      "";
  let until = "";
  if (parts.COUNT) {
    until = ` · ${parts.COUNT}×`;
  } else if (parts.UNTIL) {
    const endDate = [
      parts.UNTIL.slice(0, 4),
      parts.UNTIL.slice(4, 6),
      parts.UNTIL.slice(6, 8),
    ].join("-");
    until = ` · do ${endDate}`;
  }
  return `${base}${interval}${byDay}${until}`;
}

function rsvpLabel(status) {
  return ({
           "needs-action": "Oczekuje na odpowiedź",
           accepted: "Zaakceptowane",
           tentative: "Wstępnie zaakceptowane",
           declined: "Odrzucone"
         })[status] ||
      "Wydarzenie własne";
}

function openEventDetails(eventItem) {
  state.selectedEvent = eventItem;
  renderEventDetails();
  $("#event-details-scrim").classList.remove("hidden");
}

function renderEventDetails() {
  const eventItem = state.selectedEvent;
  if (!eventItem)
    return;

  const time = eventItem.all_day
    ? formatLongDate(eventItem.starts_at) + " · Cały dzień"
    : formatLongDate(eventItem.starts_at) + " – " + clockTime(eventItem.ends_at);
  const attendees = (eventItem.attendees || []).map(safeText).join(", ") || "Brak uczestników";
  let reminder = "Brak przypomnienia";
  if (eventItem.reminder_minutes != null)
    reminder = String(eventItem.reminder_minutes) + " min przed wydarzeniem";

  // Zaproszenia można zaakceptować, odrzucić lub później zmienić odpowiedź.
  const isInvite = Boolean(eventItem.rsvp_status) && eventItem.rsvp_status !== "own";
  const rsvpButton = (status, label) => {
    const selected = eventItem.rsvp_status === status;
    const buttonClass = selected ? "primary" : "";

    return [
      '<button class="',
      buttonClass,
      '" data-rsvp="',
      status,
      '" aria-pressed="',
      String(selected),
      '">',
      label,
      "</button>",
    ].join("");
  };
  let rsvpMarkup = "";
  if (isInvite) {
    const rsvpButtons = [
      rsvpButton("accepted", "Akceptuję"),
      rsvpButton("tentative", "Może"),
      rsvpButton("declined", "Odrzuć"),
    ].join("");
    rsvpMarkup = [
      '<div class="event-rsvp">',
      rsvpButtons,
      '</div><p class="event-local-note">',
      eventItem.id.startsWith("google:")
        ? "Odpowiedź zostanie wysłana do Google."
        : "Odpowiedź zapisuje się lokalnie w trybie demo.",
      "</p>",
    ].join("");
  }
  const row =
      (label,
       value,
       extra = "") => ['<div class="event-details-row"><span class="event-details-label">',
                       label,
                       "</span><span>",
                       value,
                       extra,
                       "</span></div>",
  ].join("");

  let rawRule = "";
  if (eventItem.recurrence_rule) {
    rawRule = ' <code class="rrule">' + safeText(eventItem.recurrence_rule) + "</code>";
  }
  let descriptionMarkup = "";
  if (eventItem.description) {
    descriptionMarkup = '<p class="event-description">' + safeText(eventItem.description) + "</p>";
  }

  const status = safeText(eventItem.rsvp_status || "own");
  const eventColor = safeColor(eventItem.color);
  const eventTitle = safeText(eventItem.title);
  const statusLabel = safeText(rsvpLabel(eventItem.rsvp_status));
  const location = safeText(eventItem.location || "Bez lokalizacji");
  const organizer = safeText(eventItem.organizer || "Ty");
  const recurrence = safeText(recurrenceLabel(eventItem.recurrence_rule));
  const detailsMarkup = [
    "<h3><i class=\"event-color-dot\" style=\"--event-color: ",
    eventColor,
    "\"></i>",
    eventTitle,
    "</h3>",
    '<span class="rsvp-pill rsvp-',
    status,
    '">',
    statusLabel,
    "</span>",
    row("Kiedy", safeText(time)),
    row("Gdzie", location),
    row("Organizator", organizer),
    row("Uczestnicy", attendees),
    row("Powtarzanie", recurrence, rawRule),
    row("Przypomnienie", safeText(reminder)),
    descriptionMarkup,
    rsvpMarkup,
    eventItem.id.startsWith("google:") && eventItem.rsvp_status === "own"
      ? `<div class="event-actions">
           <button class="text-button" data-event-edit>Edytuj</button>
           <button class="text-button" data-event-delete>Usuń wydarzenie</button>
         </div>`
      : "",
  ].join("");

  $("#event-details-title").textContent = "Szczegóły wydarzenia";
  $("#event-details-body").innerHTML = detailsMarkup;
}
function closeEventDetails() {
  $("#event-details-scrim").classList.add("hidden");
  state.selectedEvent = null;
}

let editingEvent = null;
let eventDateMonth = null;
let eventFormDuration = 60 * 60 * 1000;

function localEventTimestamp(date) {
  const hours = String(date.getHours()).padStart(2, "0");
  const minutes = String(date.getMinutes()).padStart(2, "0");
  return `${dateIso(date)}T${hours}:${minutes}:00`;
}

function setEventEnd(date) {
  $("#event-end-date").value = dateIso(date);
  $("#event-end-time").value =
      `${String(date.getHours()).padStart(2, "0")}:${String(date.getMinutes()).padStart(2, "0")}`;
}

function eventFormStart() {
  return new Date(`${$("#event-date").value}T${$("#event-time").value}:00`);
}

function updateEventEndFromStart() {
  if ($("#event-all-day").checked) {
    $("#event-end-date").value = $("#event-date").value;
    return;
  }
  const start = eventFormStart();
  if (!Number.isNaN(start.getTime())) {
    setEventEnd(new Date(start.getTime() + eventFormDuration));
  }
}

function updateAllDayFields() {
  const allDay = $("#event-all-day").checked;
  $("#event-time").disabled = allDay;
  $("#event-end-time").disabled = allDay;
  if (allDay) {
    $("#event-end-date").value = $("#event-date").value;
  } else {
    updateEventEndFromStart();
  }
}

function parseEventDate(value) {
  const parts = /^(\d{4})-(\d{2})-(\d{2})$/.exec(value);
  if (!parts) return null;
  const date = new Date(Number(parts[1]), Number(parts[2]) - 1, Number(parts[3]));
  return dateIso(date) === value ? date : null;
}

function closeEventDatePicker() {
  $("#event-date-picker").classList.add("hidden");
  $("#event-date-toggle").setAttribute("aria-expanded", "false");
}

function selectEventDate(date) {
  $("#event-date").value = dateIso(date);
  updateEventEndFromStart();
  closeEventDatePicker();
  $("#event-date-toggle").focus();
}

function renderEventDatePicker() {
  const month = eventDateMonth;
  const selected = $("#event-date").value;
  const today = dateIso(new Date());
  $("#event-date-month").textContent = new Intl.DateTimeFormat("pl-PL", {
    month: "long",
    year: "numeric",
  }).format(month);

  const first = mondayOf(month);
  const daysInMonth = new Date(month.getFullYear(), month.getMonth() + 1, 0).getDate();
  const leadingDays = (month.getDay() + 6) % 7;
  const cellCount = Math.ceil((leadingDays + daysInMonth) / 7) * 7;
  const container = $("#event-date-days");
  container.replaceChildren();

  for (let index = 0; index < cellCount; index += 1) {
    const date = shiftDate(first, index);
    const value = dateIso(date);
    const button = document.createElement("button");
    button.type = "button";
    button.textContent = String(date.getDate());
    button.dataset.date = value;
    button.classList.toggle("outside-month", date.getMonth() !== month.getMonth());
    button.classList.toggle("selected", value === selected);
    button.classList.toggle("today", value === today);
    button.setAttribute("aria-label", new Intl.DateTimeFormat("pl-PL", {
      dateStyle: "full",
    }).format(date));
    button.setAttribute("aria-pressed", String(value === selected));
    button.addEventListener("click", () => selectEventDate(date));
    button.addEventListener("keydown", (event) => {
      const offsets = {ArrowLeft: -1, ArrowRight: 1, ArrowUp: -7, ArrowDown: 7};
      const offset = offsets[event.key];
      if (offset === undefined) return;
      event.preventDefault();
      const next = shiftDate(date, offset);
      if (next.getMonth() !== month.getMonth() || next.getFullYear() !== month.getFullYear()) {
        eventDateMonth = new Date(next.getFullYear(), next.getMonth(), 1);
        renderEventDatePicker();
      }
      container.querySelector(`[data-date="${dateIso(next)}"]`)?.focus();
    });
    container.append(button);
  }
}

function changeEventDateMonth(offset) {
  eventDateMonth = new Date(
    eventDateMonth.getFullYear(),
    eventDateMonth.getMonth() + offset,
    1,
  );
  renderEventDatePicker();
}

function initializeEventDatePicker() {
  $("#event-date-toggle").addEventListener("click", () => {
    const picker = $("#event-date-picker");
    if (!picker.classList.contains("hidden")) {
      closeEventDatePicker();
      return;
    }
    const selected = parseEventDate($("#event-date").value) || new Date();
    eventDateMonth = new Date(selected.getFullYear(), selected.getMonth(), 1);
    renderEventDatePicker();
    picker.classList.remove("hidden");
    $("#event-date-toggle").setAttribute("aria-expanded", "true");
    picker.querySelector(`[data-date="${dateIso(selected)}"]`)?.focus();
  });
  $("#event-date-prev").addEventListener("click", () => changeEventDateMonth(-1));
  $("#event-date-next").addEventListener("click", () => changeEventDateMonth(1));
  $("#event-date").addEventListener("change", () => {
    closeEventDatePicker();
    updateEventEndFromStart();
  });
  $("#event-time").addEventListener("change", updateEventEndFromStart);
  $("#event-all-day").addEventListener("change", updateAllDayFields);
  const rememberDuration = () => {
    if ($("#event-all-day").checked) return;
    const end = new Date(`${$("#event-end-date").value}T${$("#event-end-time").value}:00`);
    const duration = end.getTime() - eventFormStart().getTime();
    if (duration > 0) eventFormDuration = duration;
  };
  $("#event-end-date").addEventListener("change", rememberDuration);
  $("#event-end-time").addEventListener("change", rememberDuration);
  $$("[data-event-day]").forEach((button) => {
    button.addEventListener("click", () => {
      const offset = Number(button.dataset.eventDay);
      selectEventDate(shiftDate(new Date(), offset));
    });
  });
}

function openEventForm(date = dateIso(state.calendarCursor), time = "10:00") {
  if (state.online && !state.googleServicesAvailable) {
    return;
  }
  editingEvent = null;
  closeEventDatePicker();
  $("#event-title-heading").textContent = "Nowe wydarzenie";
  $("#event-recurrence").disabled = false;
  $("#event-reminder").disabled = false;
  $("#event-date").value = date;
  $("#event-time").value = time;
  eventFormDuration = 60 * 60 * 1000;
  $("#event-all-day").checked = false;
  $("#event-time").disabled = false;
  $("#event-end-time").disabled = false;
  updateEventEndFromStart();
  $("#event-title-input").value = "";
  $("#event-location").value = "";
  $("#event-description").value = "";
  $("#event-recurrence").value = "";
  $("#event-reminder").value = "15";
  $("#event-scrim").classList.remove("hidden");
  window.setTimeout(() => $("#event-title-input").focus(), 40);
}

function closeEventForm() {
  editingEvent = null;
  closeEventDatePicker();
  $("#event-scrim").classList.add("hidden");
}

async function submitEvent(event) {
  event.preventDefault();
  const title = $("#event-title-input").value.trim();
  const day = $("#event-date").value;
  const time = $("#event-time").value;
  const allDay = $("#event-all-day").checked;
  const start = allDay ? parseEventDate(day) : new Date(`${day}T${time}:00`);
  const endDay = $("#event-end-date").value;
  const end = allDay
    ? parseEventDate(endDay)
    : new Date(`${endDay}T${$("#event-end-time").value}:00`);
  if (!title) {
    toast("Podaj nazwę wydarzenia.", "error");
    $("#event-title-input").focus();
    return;
  }
  if (!start || !end || Number.isNaN(start.getTime()) || Number.isNaN(end.getTime()) ||
      (allDay ? end < start : end <= start)) {
    toast("Sprawdź datę i godzinę zakończenia wydarzenia.", "error");
    return;
  }
  // Google zapisuje koniec wydarzenia całodniowego jako datę wyłączną.
  const exclusiveEnd = allDay ? shiftDate(end, 1) : end;
  try {
    const reminderValue = $("#event-reminder").value;
    const payload = {
      title,
      startsAt: localEventTimestamp(start),
      endsAt: localEventTimestamp(exclusiveEnd),
      allDay,
      location: $("#event-location").value.trim(),
      description: $("#event-description").value.trim(),
      recurrenceRule: $("#event-recurrence").value,
      reminderMinutes: reminderValue ? Number(reminderValue) : null,
    };
    if (editingEvent) {
      await call("update_google_event", {...payload, id: editingEvent.id});
    } else {
      await call("create_event", payload);
    }
    closeEventForm();
    state.calendarCursor = start;
    await renderCalendar();
    toast(state.googleServicesAvailable ? "Wydarzenie zapisane w Google" :
      "Wydarzenie zapisane w lokalnym kalendarzu");
  } catch (error) {
    toast(`Nie udało się zapisać wydarzenia: ${errorText(error)}`, "error");
  }
}

function toggleTheme() {
  setTheme(document.documentElement.dataset.theme === "dark" ? "light" : "dark");
  if (state.view === "settings")
    renderSettings();
}

function anyModalOpen() {
  return [
    "#compose-scrim", "#event-scrim", "#event-details-scrim",
    "#account-scrim", "#trash-confirm-scrim", "#contact-scrim",
    "#offline-queue-scrim", "#gmail-label-scrim",
    "#attachment-preview-scrim", "#local-category-scrim", "#reminder-scrim",
    "#help-scrim",
  ].some(
      (selector) => !$(selector).classList.contains("hidden"));
}

// True while the user types: inputs, textareas, selects and editable content.
function isEditingTarget(element) {
  if (!element)
    return false;
  if (element.isContentEditable)
    return true;
  return ["INPUT", "TEXTAREA", "SELECT"].includes(element.tagName);
}

function selectedThread() {
  return state.threads.find((item) => item.id === state.selectedId);
}

function visibleThreadForSource(id) {
  return state.threads.find((item) =>
    item.id === id || (item.sourceId === id && item.accountId === state.account?.id));
}

function moveCalendar(direction) {
  if (state.calendarMode === "month") {
    state.calendarCursor = new Date(
        state.calendarCursor.getFullYear(), state.calendarCursor.getMonth() + direction, 1);
  } else {
    const dayStep = state.calendarMode === "day" ? 1 : 7;
    state.calendarCursor = shiftDate(state.calendarCursor, dayStep * direction);
  }
  return renderCalendar();
}

function bindEvents() {
  const searchFilters = $("#search-filters");
  const closeSearchFilters = () => {
    searchFilters.classList.add("hidden");
    $("#search-filters-toggle").setAttribute("aria-expanded", "false");
  };
  $("#search-filters-toggle").addEventListener("click", () => {
    if (!searchFilters.classList.contains("hidden")) {
      closeSearchFilters();
      return;
    }
    const accounts = $("#search-account");
    accounts.replaceChildren(new Option("Wszystkie konta", ""));
    for (const account of state.savedAccounts) {
      accounts.add(new Option(account.email, account.id));
    }
    searchFilters.classList.remove("hidden");
    $("#search-filters-toggle").setAttribute("aria-expanded", "true");
    $("#search-sender").focus();
  });
  $("#search-filters-close").addEventListener("click", closeSearchFilters);
  searchFilters.addEventListener("keydown", (event) => {
    if (event.key === "Escape") {
      event.stopPropagation();
      closeSearchFilters();
      $("#search-filters-toggle").focus();
    }
  });
  searchFilters.addEventListener("submit", guarded(async (event) => {
    event.preventDefault();
    const search = {
      query: $("#search-input").value.trim(),
      sender: $("#search-sender").value.trim(),
      subject: $("#search-subject").value.trim(),
      after: $("#search-after").value,
      before: $("#search-before").value,
      accountId: $("#search-account").value || null,
      hasAttachments: $("#search-attachments").checked,
    };
    if (search.after && search.before && search.after > search.before) {
      toast("Data końcowa musi być późniejsza od początkowej.", "error");
      return;
    }
    const results = await call("search_cached", {search});
    state.remoteSearch = {query: search.query, results: results.map(accountThread)};
    state.query = search.query;
    closeSearchFilters();
    setView("mail");
    await loadThreads(false);
  }, "Nie udało się wyszukać wiadomości"));
  const unifiedToggle = $("#unified-inbox");
  unifiedToggle.checked = state.unifiedInbox;
  unifiedToggle.addEventListener("change", guarded(async () => {
    state.unifiedInbox = unifiedToggle.checked;
    writePreference("goshawk-unified-inbox", String(state.unifiedInbox));
    clearThreadChecks();
    if (state.folder === "inbox") await loadThreads(false);
  }, "Nie udało się zmienić widoku skrzynki"));
  const closeOfflineQueue = () => {
    discardOfflineConfirmed = false;
    $("#offline-queue-discard").textContent = "Odrzuć konflikty";
    $("#offline-queue-scrim").classList.add("hidden");
  };
  $("#offline-queue-button").addEventListener("click", () => {
    $("#offline-queue-scrim").classList.remove("hidden");
  });
  $("#offline-queue-close").addEventListener("click", closeOfflineQueue);
  $("#offline-queue-discard").addEventListener("click", guarded(async () => {
    if (!discardOfflineConfirmed) {
      discardOfflineConfirmed = true;
      $("#offline-queue-discard").textContent = "Potwierdź odrzucenie";
      return;
    }
    await call("discard_blocked_offline_flags");
    closeOfflineQueue();
    await refreshOfflineQueue();
    await loadThreads();
  }, "Nie udało się odrzucić konfliktów"));
  $("#offline-queue-retry").addEventListener("click", guarded(async () => {
    try {
      await call("sync_account");
      await loadThreads();
    } catch (error) {
      toast(friendlySyncError(error), "error");
    } finally {
      await refreshOfflineQueue();
    }
  }, "Synchronizacja kolejki nie powiodła się"));
  $$(".rail-button[data-view]")
      .forEach((button) => button.addEventListener("click", () => setView(button.dataset.view)));
  $("#local-category-add").addEventListener("click", () => openLocalCategoryEditor());
  $("#local-category-cancel").addEventListener("click", () => {
    $("#local-category-scrim").classList.add("hidden");
  });
  $("#local-category-form").addEventListener("submit", guarded(async (event) => {
    event.preventDefault();
    const values = {
      name: $("#local-category-name").value.trim(),
      color: $("#local-category-color").value,
    };
    if (editingLocalCategory) {
      await call("update_local_category", {id: editingLocalCategory, ...values});
    } else {
      await call("create_local_category", values);
    }
    await refreshLocalCategories();
    toast(editingLocalCategory ? "Kategoria została zmieniona" : "Kategoria została dodana lokalnie");
  }, "Nie udało się zapisać kategorii"));
  $("#local-category-delete").addEventListener("click", guarded(async () => {
    if (!editingLocalCategory) return;
    if (!confirmCategoryDelete) {
      confirmCategoryDelete = true;
      $("#local-category-delete").textContent = "Potwierdź usunięcie kategorii";
      return;
    }
    await call("delete_local_category", {id: editingLocalCategory});
    if (state.quickFilters.categoryId === editingLocalCategory) {
      state.quickFilters.categoryId = null;
      if (state.folder === "all-mail") {
        state.folder = "inbox";
        $$(".folder-link").forEach((button) => {
          button.classList.toggle("active", button.dataset.folder === "inbox");
        });
      }
    }
    await refreshLocalCategories();
    toast("Kategoria usunięta. Wiadomości pozostały w skrzynce.");
  }, "Nie udało się usunąć kategorii"));
  $$("[data-reminder-preset]").forEach((button) => {
    button.addEventListener("click", () => {
      $("#reminder-date").value = localDateTimeValue(reminderPreset(button.dataset.reminderPreset));
    });
  });
  $("#reminder-cancel").addEventListener("click", () => {
    $("#reminder-scrim").classList.add("hidden");
  });
  $("#reminder-form").addEventListener("submit", guarded(async (event) => {
    event.preventDefault();
    const due = Math.floor(new Date($("#reminder-date").value).getTime() / 1000);
    if (!Number.isFinite(due) || due <= Date.now() / 1000) {
      toast("Wybierz przyszły termin", "error");
      return;
    }
    await call("set_mail_reminder", {id: reminderThreadId, due});
    $("#reminder-scrim").classList.add("hidden");
    toast("Przypomnienie zapisane");
    await syncFolderCounts();
    await loadThreads(false);
  }, "Nie udało się zapisać przypomnienia"));
  $("#reminder-remove").addEventListener("click", guarded(async () => {
    await call("set_mail_reminder", {id: reminderThreadId, due: null});
    $("#reminder-scrim").classList.add("hidden");
    toast("Przypomnienie usunięte");
    await loadThreads(false);
  }, "Nie udało się usunąć przypomnienia"));
  $("#gmail-label-add").addEventListener("click", () => openGmailLabelEditor());
  $("#gmail-label-rename").addEventListener("click", () => {
    if (state.gmailLabelId) openGmailLabelEditor(state.gmailLabelId);
  });
  $("#gmail-label-cancel").addEventListener("click", () => {
    $("#gmail-label-scrim").classList.add("hidden");
  });
  $("#gmail-label-retry").addEventListener("click", () => syncGmailLabels(true));
  $("#gmail-label-more").addEventListener("click", guarded(async () => {
    const categoryId = state.gmailLabelId;
    if (!categoryId) return;
    const button = $("#gmail-label-more");
    button.disabled = true;
    try {
      const remaining = await call("load_gmail_label", {categoryId});
      if (state.gmailLabelId !== categoryId) return;
      button.classList.toggle("hidden", !remaining);
      await loadThreads();
    } finally {
      button.disabled = false;
    }
  }, "Nie udało się pobrać wiadomości"));
  $("#gmail-label-form").addEventListener("submit", guarded(async (event) => {
    event.preventDefault();
    const name = $("#gmail-label-name").value.trim();
    await call("save_gmail_label", {categoryId: state.gmailLabelEditing, name});
    $("#gmail-label-scrim").classList.add("hidden");
    await syncGmailLabels(true);
    toast("Etykieta Gmail została zapisana");
  }, "Nie udało się zapisać etykiety"));
  $$(".folder-link:not(.gmail-label-link)")
      .forEach((button) => button.addEventListener("click", guarded(async () => {
                                                     clearThreadChecks();
                                                     state.remoteSearch = null;
                                                     if (state.folder === "all-mail") {
                                                       state.quickFilters.categoryId = null;
                                                     }
                                                     state.folder = button.dataset.folder;
                                                     rememberView();
                                                     state.gmailLabelId = null;
                                                     state.gmailLabelName = "";
                                                     $("#gmail-label-more").classList.add("hidden");
                                                     renderGmailLabels();
                                                     state.selectedId = null;
                                                     state.query = "";
                                                     $("#search-input").value = "";
                                                     $$(".folder-link")
                                                         .forEach(
                                                             (item) => item.classList.toggle(
                                                                 "active", item === button));
                                                     await loadThreads(false);
                                                   }, "Nie udało się otworzyć folderu")));
  $$(".focus-tab")
      .forEach((button) => button.addEventListener("click", guarded(async () => {
                                                     state.focus = button.dataset.focus;
                                                     $$(".focus-tab")
                                                         .forEach(
                                                             (item) => item.classList.toggle(
                                                                 "active", item === button));
                                                     await loadThreads(false);
                                                   }, "Nie udało się przełączyć widoku")));
  $("#quick-filters").addEventListener("click", guarded(async (event) => {
                                         const filter = event.target.closest("[data-filter]");
                                         const category =
                                             event.target.closest("[data-category-filter]");
                                         if (!filter && !category)
                                           return;
                                         if (filter)
                                           state.quickFilters[filter.dataset.filter] =
                                               !state.quickFilters[filter.dataset.filter];
                                         if (category)
                                           state.quickFilters.categoryId =
                                               state.quickFilters.categoryId ===
                                                   category.dataset.categoryFilter ?
                                               null :
                                               category.dataset.categoryFilter;
                                         renderQuickFilters();
                                         await loadThreads(false);
                                       }, "Nie udało się zastosować filtra"));
  const openThread = guarded(async (id) => {
    await selectThread(id);
    if (state.folder === "drafts") await openDraft(id);
  }, "Nie udało się otworzyć rozmowy");
  $("#bulk-select-all").addEventListener("change", (event) => {
    clearThreadChecks();
    if (event.currentTarget.checked) {
      state.threads.forEach((thread) => state.checkedThreads.add(thread.id));
    }
    updateThreadChecks();
  });
  $("#bulk-clear").addEventListener("click", () => {
    clearThreadChecks();
    updateThreadChecks();
  });
  $("#bulk-delete").addEventListener("click", deleteCheckedThreads);
  $("#thread-list").addEventListener("scroll", () => {
    const list = $("#thread-list");
    const nearBottom = list.scrollHeight - list.scrollTop - list.clientHeight < 120;
    if (nearBottom && !state.history.error && state.history.available) loadOlderMail();
  });
  $("#thread-list").addEventListener("click", (event) => {
    const priority = event.target.closest("[data-priority-thread]");
    if (priority) {
      guarded(setThreadPriority, "Nie udało się zmienić priorytetu")(
        priority.dataset.priorityThread);
      return;
    }
    const check = event.target.closest("[data-check-thread]");
    if (check) {
      checkThread(check.dataset.checkThread, check.checked, event.shiftKey);
      return;
    }
    const card = event.target.closest(".thread-card");
    if (card)
      openThread(card.dataset.id);
  });
  $("#thread-list").addEventListener("keydown", (event) => {
    if (event.target.closest("[data-priority-thread]")) return;
    const card = event.target.closest(".thread-card");
    if (event.target.closest("[data-check-thread]")) return;
    if (card && (event.key === "Enter" || event.key === " ")) {
      event.preventDefault();
      openThread(card.dataset.id);
    }
  });
  $("#search-input").addEventListener("input", () => {
    state.remoteSearch = null;
    state.query = $("#search-input").value;
    if (state.view !== "mail")
      setView("mail");
    window.clearTimeout(state.searchTimer);
    state.searchTimer =
        window.setTimeout(guarded(() => loadThreads(false), "Wyszukiwanie nie powiodło się"), 220);
  });
  $("#search-input").addEventListener("keydown", (event) => {
    if (event.key === "Enter" && state.online) {
      event.preventDefault();
      window.clearTimeout(state.searchTimer);
      $("#search-all").click();
    }
  });
  $("#search-all").addEventListener("click", async () => {
    const query = $("#search-input").value.trim();
    if (!query) {
      $("#search-input").focus();
      return;
    }
    const button = $("#search-all");
    const accountId = state.account?.id;
    const previousLabel = button.textContent;
    button.disabled = true;
    button.textContent = "Szukam…";
    try {
      const results = await call("search_mailbox", {query});
      if (state.account?.id !== accountId || $("#search-input").value.trim() !== query) return;
      state.query = query;
      state.remoteSearch = {query, results};
      await loadThreads(false);
    } catch (error) {
      toast(friendlySyncError(error), "error");
    } finally {
      button.disabled = false;
      button.textContent = previousLabel;
    }
  });
  $("#sync-button").addEventListener("click", async () => {
    $("#sync-button").disabled = true;
    try {
      if (state.online) {
        const count = await call("sync_account");
        toast(`Zsynchronizowano wiadomości: ${count}`);
        syncGoogleServices(true);
        syncGmailLabels(true);
      } else {
        toast("Lokalna skrzynka odświeżona");
      }
      await syncFolderCounts();
      await loadThreads();
    } catch (error) {
      toast(friendlySyncError(error), "error");
    } finally {
      try {
        applySyncStatus(await call("get_sync_status"));
      } catch {
        $("#sync-button").disabled = false;
      }
    }
  });
  $("#theme-button").addEventListener("click", toggleTheme);
  $("#profile-button").addEventListener("click", toggleProfileMenu);
  $("#profile-add-account").addEventListener("click", () => {
    showAccountDialog();
    clearAccountFields();
    showAccountFields(true);
    $("#account-email").focus();
  });
  $("#profile-manage-accounts").addEventListener("click", showAccountDialog);
  document.addEventListener("click", (event) => {
    if (!$("#profile-menu-anchor").contains(event.target)) closeProfileMenu();
  });
  document.addEventListener("focusin", (event) => {
    if (!$("#profile-menu-anchor").contains(event.target)) closeProfileMenu();
  });
  $("#profile-menu").addEventListener("keydown", (event) => {
    if (!["ArrowDown", "ArrowUp", "Home", "End"].includes(event.key)) return;
    const buttons = $$("button:not(:disabled)", $("#profile-menu"));
    if (!buttons.length) return;
    const index = buttons.indexOf(document.activeElement);
    let next = index;
    if (event.key === "Home") next = 0;
    else if (event.key === "End") next = buttons.length - 1;
    else if (event.key === "ArrowDown") next = (index + 1) % buttons.length;
    else next = (index - 1 + buttons.length) % buttons.length;
    event.preventDefault();
    buttons[next].focus();
  });
  $("#account-switcher").addEventListener("click", showAccountDialog);
  $("#close-account").addEventListener("click", closeAccountDialog);
  $("#account-form").addEventListener("submit", configureAccount);
  $("#discover-account").addEventListener("click", discoverAccount);
  $("#google-login").addEventListener("click", loginWithGoogle);
  $("#google-back").addEventListener("click", () => {
    googleManual = false;
    $("#account-password").value = "";
    updateGoogleFields();
  });
  $("#google-manual").addEventListener("click", () => {
    googleManual = true;
    updateGoogleFields();
    discoverAccount();
  });
  $("#account-email").addEventListener("input", (event) => {
    googleManual = false;
    updateGoogleFields();
    if (discoveredAccountEmail && event.currentTarget.value.trim() !== discoveredAccountEmail) {
      discoveredAccountEmail = null;
      $("#account-imap-host").value = "";
      $("#account-smtp-host").value = "";
      $("#account-result").textContent = "";
    }
  });
  $("#account-email").addEventListener("blur", (event) => {
    const email = event.currentTarget;
    const hostsAreEmpty =
      !$("#account-imap-host").value.trim() && !$("#account-smtp-host").value.trim();
    if (
      email.value.trim() &&
      email.validity.valid &&
      (!isGmailAddress(email.value) || googleManual) &&
      hostsAreEmpty &&
      event.relatedTarget !== $("#discover-account") &&
      event.relatedTarget !== $("#close-account") &&
      !$("#discover-account").disabled
    ) {
      discoverAccount();
    }
  });
  $("#list-more").addEventListener("click", () => {
    const menu = $("#list-more-menu");
    const opening = menu.classList.contains("hidden");
    closeListMoreMenu();
    closeSortMenu();
    if (!opening) return;

    const selectButton = menu.querySelector('[data-list-action="select"]');
    const bulkToolbar = $("#bulk-toolbar");
    selectButton.disabled = $("#bulk-select-all").disabled ||
      bulkToolbar.classList.contains("hidden");
    menu.classList.remove("hidden");
    $("#list-more").setAttribute("aria-expanded", "true");
    menu.querySelector("button")?.focus();
  });
  $("#list-more-menu").addEventListener("click", (event) => {
    const button = event.target.closest("[data-list-action]");
    if (!button || button.disabled) return;

    closeListMoreMenu();
    if (button.dataset.listAction === "sync") {
      $("#sync-button").click();
    } else if (button.dataset.listAction === "sort") {
      $("#sort-button").click();
    } else if (button.dataset.listAction === "select") {
      const selectAll = $("#bulk-select-all");
      if (!selectAll.checked) selectAll.click();
      $("#list-more").focus();
    }
  });
  document.addEventListener("click", (event) => {
    if (!event.target.closest(".list-more-control")) closeListMoreMenu();
  });
  const filterStrip = $("#quick-filters");
  filterStrip.addEventListener("scroll", updateFilterScroll);
  filterStrip.addEventListener("wheel", (event) => {
    if (!$(".quick-filter-strip").classList.contains("has-overflow")) return;
    if (event.deltaX || !event.deltaY) return;
    const atStart = filterStrip.scrollLeft <= 1;
    const atEnd = filterStrip.scrollLeft + filterStrip.clientWidth >= filterStrip.scrollWidth - 1;
    if ((event.deltaY < 0 && atStart) || (event.deltaY > 0 && atEnd)) return;
    event.preventDefault();
    filterStrip.scrollLeft += event.deltaY;
  }, {passive: false});
  $("#filters-left").addEventListener("click", () => {
    filterStrip.scrollBy({left: -Math.max(120, filterStrip.clientWidth * 0.7), behavior: "smooth"});
  });
  $("#filters-right").addEventListener("click", () => {
    filterStrip.scrollBy({left: Math.max(120, filterStrip.clientWidth * 0.7), behavior: "smooth"});
  });
  if (typeof ResizeObserver !== "undefined") {
    const observer = new ResizeObserver(updateFilterScroll);
    observer.observe($(".quick-filter-strip"));
  }
  $("#sort-button").addEventListener("click", () => {
    const menu = $("#sort-menu");
    const open = menu.classList.contains("hidden");
    if (!open) {
      closeSortMenu();
      return;
    }
    updateSortMenu();
    menu.classList.remove("hidden");
    $("#sort-button").setAttribute("aria-expanded", "true");
    menu.querySelector(".active")?.focus();
  });
  $("#sort-menu").addEventListener("click", (event) => {
    const button = event.target.closest("[data-sort]");
    if (!button) return;
    state.sortOrder = button.dataset.sort;
    writePreference("goshawk-mail-sort", state.sortOrder);
    closeSortMenu();
    renderThreads();
    $("#thread-list").scrollTop = 0;
    $("#sort-button").focus();
  });
  document.addEventListener("click", (event) => {
    if (!event.target.closest(".list-tools, .list-more-control")) closeSortMenu();
  });
  $("#empty-compose").addEventListener("click", () => openComposer());
  $("#compose-sidebar").addEventListener("click", () => openComposer());
  $("#compose-from").addEventListener("click", () => {
    const options = $("#compose-from-options");
    const open = options.classList.toggle("hidden") === false;
    $("#compose-from").setAttribute("aria-expanded", String(open));
  });
  $("#compose-sender-field").addEventListener("keydown", (event) => {
    if (event.key === "Escape" && !$("#compose-from-options").classList.contains("hidden")) {
      event.preventDefault();
      event.stopPropagation();
      closeSenderOptions();
      $("#compose-from").focus();
    }
  });
  document.addEventListener("click", (event) => {
    if (!event.target.closest("#compose-sender-field")) closeSenderOptions();
  });
  $("#close-compose").addEventListener("click", dismissComposer);
  $("#compose-form").addEventListener("input", scheduleDraftSave);
  $("#schedule-compose").addEventListener("click", () => {
    const panel = $("#schedule-panel");
    const open = !panel.classList.toggle("hidden");
    if (open && !$("#schedule-time").value) {
      const date = new Date(Date.now() + 60 * 60 * 1000);
      date.setMinutes(date.getMinutes() - date.getTimezoneOffset());
      $("#schedule-time").value = date.toISOString().slice(0, 16);
    }
  });
  $("#schedule-confirm").addEventListener("click", scheduleCompose);
  $("#compose-add-files").addEventListener("click", async () => {
    const button = $("#compose-add-files");
    button.disabled = true;
    try {
      await addComposeFiles(await call("choose_compose_files"));
    } catch (error) {
      toast(`Nie udało się dodać załączników: ${errorText(error)}`, "error");
    } finally {
      button.disabled = false;
    }
  });
  $("#delete-draft").addEventListener("click", guarded(removeDraft, "Nie udało się usunąć szkicu"));
  $("#compose-scrim").addEventListener("click", (event) => {
    if (event.target === $("#compose-scrim"))
      dismissComposer();
  });
  $("#compose-form").addEventListener("submit", submitCompose);
  $("#save-draft").addEventListener("click", saveDraft);
  $("#new-event-button")
      .addEventListener("click", () => openEventForm(dateIso(state.calendarCursor)));
  $("#close-event").addEventListener("click", closeEventForm);
  $("#cancel-event").addEventListener("click", closeEventForm);
  $("#event-scrim").addEventListener("click", (event) => {
    if (event.target === $("#event-scrim"))
      closeEventForm();
  });
  initializeEventDatePicker();
  $("#event-form").addEventListener("submit", submitEvent);
  $("#close-event-details").addEventListener("click", closeEventDetails);
  $("#event-details-scrim").addEventListener("click", (event) => {
    if (event.target === $("#event-details-scrim"))
      closeEventDetails();
  });
  $("#event-details-body").addEventListener("click", async (event) => {
    const edit = event.target.closest("[data-event-edit]");
    if (edit && state.selectedEvent) {
      const item = state.selectedEvent;
      closeEventDetails();
      openEventForm(item.starts_at.slice(0, 10), item.starts_at.slice(11, 16));
      editingEvent = item;
      $("#event-all-day").checked = Boolean(item.all_day);
      updateAllDayFields();
      if (item.all_day) {
        const exclusiveEnd = parseEventDate(item.ends_at.slice(0, 10));
        if (exclusiveEnd) $("#event-end-date").value = dateIso(shiftDate(exclusiveEnd, -1));
      } else {
        const end = new Date(item.ends_at);
        const start = new Date(item.starts_at);
        if (!Number.isNaN(end.getTime())) setEventEnd(end);
        if (end > start) eventFormDuration = end - start;
      }
      $("#event-title-heading").textContent = "Edytuj wydarzenie";
      $("#event-title-input").value = item.title;
      $("#event-location").value = item.location || "";
      $("#event-description").value = item.description || "";
      $("#event-recurrence").disabled = true;
      $("#event-reminder").disabled = true;
      $("#event-reminder").value = item.reminder_minutes == null ? "" : String(item.reminder_minutes);
      return;
    }
    const remove = event.target.closest("[data-event-delete]");
    if (remove && state.selectedEvent) {
      if (remove.dataset.confirm !== "yes") {
        remove.dataset.confirm = "yes";
        remove.textContent = "Potwierdź usunięcie";
        return;
      }
      remove.disabled = true;
      try {
        await call("delete_google_event", {id: state.selectedEvent.id});
        closeEventDetails();
        await renderCalendar();
        toast("Wydarzenie usunięte z Google");
      } catch (error) {
        toast(errorText(error), "error");
        remove.disabled = false;
      }
      return;
    }
    const button = event.target.closest("[data-rsvp]");
    if (!button || !state.selectedEvent || button.disabled)
      return;
    $$("[data-rsvp]", $("#event-details-body")).forEach((item) => {
      item.disabled = true;
    });
    try {
      await call(
          "respond_to_invite", {eventId: state.selectedEvent.id, status: button.dataset.rsvp});
      state.selectedEvent.rsvp_status = button.dataset.rsvp;
      const eventItem = state.events.find((item) => item.id === state.selectedEvent.id);
      if (eventItem)
        eventItem.rsvp_status = button.dataset.rsvp;
      renderEventDetails();
      if (state.view === "calendar")
        renderCalendar();
      toast(state.selectedEvent.id.startsWith("google:")
        ? "Odpowiedź wysłana do Google" : "Odpowiedź RSVP zapisana lokalnie");
    } catch (error) {
      toast(`Nie udało się zapisać RSVP: ${errorText(error)}`, "error");
      renderEventDetails();
    }
  });
  $("#calendar-prev").addEventListener("click", () => moveCalendar(-1));
  $("#calendar-next").addEventListener("click", () => moveCalendar(1));
  $("#today-button").addEventListener("click", () => {
    state.calendarCursor = new Date();
    renderCalendar();
  });
  $$("[data-calendar-view]").forEach((button) => button.addEventListener("click", () => {
    state.calendarMode = button.dataset.calendarView;
    $$("[data-calendar-view]").forEach((item) => item.classList.toggle("active", item === button));
    renderCalendar();
  }));
  $("#preview-close").addEventListener("click", closeAttachmentPreview);
  $("#preview-prev").addEventListener("click", () => changePreviewPage(-1));
  $("#preview-next").addEventListener("click", () => changePreviewPage(1));
  $("#preview-zoom-in").addEventListener("click", () => zoomAttachmentPreview(1.25));
  $("#preview-zoom-out").addEventListener("click", () => zoomAttachmentPreview(0.8));
  window.addEventListener("keydown", (event) => {
    const active = document.activeElement;
    const editing = isEditingTarget(active);
    if (event.key === "Escape") {
      if (!$("#list-more-menu").classList.contains("hidden")) {
        closeListMoreMenu();
        $("#list-more").focus();
      }
      else if (!$("#sort-menu").classList.contains("hidden")) {
        closeSortMenu();
        $("#sort-button").focus();
      }
      else if (!$("#help-scrim").classList.contains("hidden"))
        closeHelp();
      else if (!$("#profile-menu").classList.contains("hidden"))
        closeProfileMenu(true);
      else if (!$("#attachment-preview-scrim").classList.contains("hidden"))
        closeAttachmentPreview();
      else if (!$("#offline-queue-scrim").classList.contains("hidden"))
        $("#offline-queue-close").click();
      else if (!$("#local-category-scrim").classList.contains("hidden"))
        $("#local-category-cancel").click();
      else if (!$("#reminder-scrim").classList.contains("hidden"))
        $("#reminder-cancel").click();
      else if (!$("#gmail-label-scrim").classList.contains("hidden"))
        $("#gmail-label-cancel").click();
      else if (!$("#trash-confirm-scrim").classList.contains("hidden"))
        $("#trash-confirm-scrim").dispatchEvent(new Event("cancel-trash"));
      else if (!$("#account-scrim").classList.contains("hidden"))
        closeAccountDialog();
      else if (!$("#contact-scrim").classList.contains("hidden"))
        closeContactEditor();
      else if (!$("#compose-scrim").classList.contains("hidden"))
        dismissComposer();
      else if (!$("#event-date-picker").classList.contains("hidden")) {
        closeEventDatePicker();
        $("#event-date-toggle").focus();
      }
      else if (!$("#event-scrim").classList.contains("hidden"))
        closeEventForm();
      else if (!$("#event-details-scrim").classList.contains("hidden"))
        closeEventDetails();
      else if (active === $("#search-input")) {
        $("#search-input").value = "";
        state.query = "";
        loadThreads(false).catch((error) => toast(errorText(error), "error"));
        active.blur();
      }
      return;
    }
    // Shortcuts never fire behind an open dialog or while text is being typed
    // (Ctrl+N is the exception outside dialogs: it is the "new mail" accelerator).
    if (!$("#profile-menu").classList.contains("hidden") ||
        anyModalOpen() || event.altKey || event.isComposing)
      return;
    if ((event.ctrlKey || event.metaKey) && event.key.toLowerCase() === "n") {
      event.preventDefault();
      openComposer();
      return;
    }
    if (editing || event.ctrlKey || event.metaKey)
      return;
    if (event.key === "/") {
      event.preventDefault();
      if (state.view !== "mail")
        setView("mail");
      $("#search-input").focus();
      return;
    }
    if (state.view !== "mail")
      return;
    const inReader = Boolean(active?.closest?.("#reader-content"));
    const arrow = event.key === "ArrowDown" || event.key === "ArrowUp";
    // Arrow keys keep scrolling the reader when it has focus; j/k always move.
    if ((arrow && !inReader) || event.key === "j" || event.key === "k") {
      if (!state.threads.length)
        return;
      event.preventDefault();
      const index = state.threads.findIndex((item) => item.id === state.selectedId);
      const step = event.key === "ArrowDown" || event.key === "j" ? 1 : -1;
      const next = state.threads[Math.min(state.threads.length - 1, Math.max(0, index + step))];
      if (next && next.id !== state.selectedId) {
        selectThread(next.id)
            .then(() => $(`.thread-card[data-id="${CSS.escape(next.id)}"]`)?.scrollIntoView({
              block: "nearest"
            }))
            .catch((error) => toast(errorText(error), "error"));
      }
      return;
    }
    const thread = selectedThread();
    if (!thread)
      return;
    const key = event.key.toLowerCase();
    if (key === "r") {
      event.preventDefault();
      handleReaderAction(event.shiftKey ? "reply-all" : "reply", thread);
    } else if (key === "u") {
      event.preventDefault();
      handleReaderAction("mark-unread", thread);
    } else if (event.key === "Delete") {
      event.preventDefault();
      handleReaderAction("delete", thread);
    }
  });
}

bindEvents();
bindHelp();
bindContactEvents();
initialize();
