// Książka adresowa jest wspólna dla lokalnych kont Goshawk.
let contactNames = new Map();

function contactName(email, fallback) {
  const key = String(email || "").toLowerCase();
  return contactNames.get(key) || fallback;
}

async function refreshContacts() {
  const local = await call("list_contacts", {query: ""});
  const accountId = state.account?.id;
  const google = state.googleServicesAvailable ? await call("list_google_contacts") : [];
  if (state.account?.id !== accountId) return;
  const localEmails = new Set(local
    .map((contact) => contact.email.trim().toLowerCase())
    .filter(Boolean));
  state.contacts = [
    ...local,
    ...google.filter((contact) =>
      !contact.email || !localEmails.has(contact.email.trim().toLowerCase()))
      .map((contact) => ({...contact, google: true})),
  ];
  contactNames = new Map(state.contacts.filter((contact) => contact.email)
    .map((contact) => [contact.email.toLowerCase(), contact.name]));
}

function renderContactCards() {
  const query = $("#contact-search").value.trim().toLowerCase();
  const matches = state.contacts.filter((contact) =>
    [contact.name, contact.email, contact.phone].some(
      (value) => String(value || "").toLowerCase().includes(query)));
  const list = $("#contact-list");
  if (!matches.length) {
    list.innerHTML = `<div class="empty-service-state" role="status">
      <h3>${query ? "Brak pasujących kontaktów" : "Książka adresowa jest pusta"}</h3>
      <p>${query ? "Zmień wyszukiwane słowa." : "Dodaj kontakt lub zaimportuj plik vCard."}</p>
    </div>`;
    return;
  }
  list.innerHTML = matches.map((contact) => `
    <article class="utility-card contact-card">
      <h3>${safeText(contact.name)}</h3>
      <p>${contact.email ? safeText(contact.email) : "Brak adresu e-mail"}</p>
      ${contact.google ? "<small>Google</small>" : ""}
      ${contact.phone ? `<p>${safeText(contact.phone)}</p>` : ""}
      ${contact.notes ? `<p>${safeText(contact.notes)}</p>` : ""}
      <div class="contact-actions">
        ${contact.email ?
          `<button class="text-button" data-contact-write="${safeText(contact.id)}">Napisz</button>` : ""}
        ${contact.readOnly ? "" :
          `<button class="text-button" data-contact-edit="${safeText(contact.id)}">Edytuj</button>`}
      </div>
    </article>`).join("");
  $$("[data-contact-edit]", list).forEach((button) => {
    button.addEventListener("click", () => {
      openContactEditor(state.contacts.find((contact) => contact.id === button.dataset.contactEdit));
    });
  });
  $$("[data-contact-write]", list).forEach((button) => {
    button.addEventListener("click", () => {
      const contact = state.contacts.find((item) => item.id === button.dataset.contactWrite);
      if (contact) openComposer({to: contact.email});
    });
  });
}

function renderContacts() {
  $("#utility-pane").innerHTML = `
    <div class="utility-head">
      <span class="eyebrow">KSIĄŻKA ADRESOWA</span>
      <h1>Kontakty</h1>
      <p>Kontakty lokalne oraz kontakty aktywnego konta Google.</p>
    </div>
    <div class="contact-toolbar">
      <input id="contact-search" type="search" placeholder="Szukaj kontaktów" aria-label="Szukaj kontaktów">
      <button class="primary-button" id="contact-new">Nowy kontakt</button>
      ${state.googleServicesAvailable
        ? '<button class="text-button" id="contact-google-new">Nowy w Google</button>' : ""}
      <button class="text-button" id="contact-import">Importuj vCard</button>
      <button class="text-button" id="contact-export">Eksportuj vCard</button>
    </div>
    <div class="utility-grid" id="contact-list"></div>`;
  if (state.googleServicesAvailable) {
    $(".utility-head", $("#utility-pane")).append(googleServiceNotice("contacts"));
  }
  $("#contact-search").addEventListener("input", renderContactCards);
  $("#contact-new").addEventListener("click", () => openContactEditor());
  $("#contact-google-new")?.addEventListener("click", () => openContactEditor({google: true}));
  $("#contact-import").addEventListener("click", async () => {
    try {
      const result = await call("import_contacts");
      if (result) {
        await refreshContacts();
        renderContactCards();
        toast(`Zaimportowano ${result[0]}, pominięto duplikaty: ${result[1]}`);
      }
    } catch (error) {
      await refreshContacts().catch(console.warn);
      renderContactCards();
      toast(`Import nie powiódł się: ${errorText(error)}`, "error");
    }
  });
  $("#contact-export").addEventListener("click", async () => {
    try {
      if (await call("export_contacts")) toast("Kontakty wyeksportowane");
    } catch (error) {
      toast(`Eksport nie powiódł się: ${errorText(error)}`, "error");
    }
  });
  renderContactCards();
}

function openContactEditor(contact = {}) {
  state.contactEditorId = contact.id || null;
  state.contactEditorGoogle = Boolean(contact.google || contact.id?.startsWith("google:"));
  state.contactOriginal = contact.id ? {...contact} : null;
  $("#contact-title").textContent = contact.id ? "Edytuj kontakt" : "Nowy kontakt";
  $("#contact-name").value = contact.name || "";
  $("#contact-email").value = contact.email || "";
  $("#contact-email").required = !state.contactEditorGoogle;
  $("#contact-phone").value = contact.phone || "";
  $("#contact-notes").value = contact.notes || "";
  $("#contact-notes").disabled = state.contactEditorGoogle;
  $("#contact-delete").classList.toggle("hidden", !contact.id);
  $("#contact-delete").textContent = "Usuń kontakt";
  $("#contact-scrim").classList.remove("hidden");
  $("#contact-name").focus();
}

function closeContactEditor() {
  $("#contact-scrim").classList.add("hidden");
  state.contactEditorId = null;
  state.contactEditorGoogle = false;
  state.contactOriginal = null;
}

function updateContactViews() {
  if (state.view === "contacts") renderContacts();
  if (state.view === "mail") {
    renderThreads();
    if (state.currentConversation) renderReader(state.currentConversation);
  }
}

async function refreshRecipientHistory() {
  const composer = state.composer;
  state.recipientHistory = [];
  try {
    const senderAccountId = composer?.senderAccountId || null;
    const history = await call("recipient_history", {senderAccountId});
    if (state.composer !== composer || composer?.senderAccountId !== senderAccountId) return;
    state.recipientHistory = history;
    if (document.activeElement === $("#compose-to")) {
      recipientSuggestions($("#compose-to"), $("#contact-suggestions"));
    } else if (document.activeElement === $("#compose-cc")) {
      recipientSuggestions($("#compose-cc"), $("#cc-suggestions"));
    }
  } catch (error) {
    console.warn("Historia odbiorców:", error);
  }
}

function recipientSuggestions(input, list) {
  const token = input.value.split(/[,;]/).at(-1).trim().toLowerCase();
  const candidates = [...state.contacts, ...(state.recipientHistory || [])];
  const unique = new Map();
  for (const contact of candidates) {
    if (!contact.email) continue;
    const key = contact.email.toLowerCase();
    if (!unique.has(key)) unique.set(key, contact);
  }
  const matches = token.length < 2 ? [] : [...unique.values()].filter((contact) =>
    contact.name.toLowerCase().includes(token) || contact.email.toLowerCase().includes(token)
  ).slice(0, 6);
  list.replaceChildren();
  matches.forEach((contact) => {
    const button = document.createElement("button");
    button.type = "button";
    button.setAttribute("role", "option");
    button.dataset.suggestion = contact.id;
    const name = document.createElement("strong");
    name.textContent = contact.name;
    const email = document.createElement("span");
    email.textContent = contact.email;
    button.append(name, email);
    button.addEventListener("mousedown", (event) => event.preventDefault());
    button.addEventListener("click", () => selectRecipient(input, list, contact));
    list.append(button);
  });
  list.classList.toggle("hidden", matches.length === 0);
  input.setAttribute("aria-expanded", String(matches.length > 0));
}

function selectRecipient(input, list, contact) {
  const prefix = input.value.match(/^.*[,;]/)?.[0] || "";
  input.value = prefix + (prefix ? " " : "") + contact.email;
  list.classList.add("hidden");
  input.setAttribute("aria-expanded", "false");
  input.focus();
  scheduleDraftSave();
}

function bindRecipientSuggestions(input, list) {
  input.setAttribute("aria-controls", list.id);
  input.setAttribute("aria-expanded", "false");
  input.addEventListener("input", () => recipientSuggestions(input, list));
  input.addEventListener("blur", () => {
    list.classList.add("hidden");
    input.setAttribute("aria-expanded", "false");
  });
  input.addEventListener("keydown", (event) => {
    const options = $$("[data-suggestion]", list);
    if (list.classList.contains("hidden") || !options.length) return;
    if (event.key === "Escape") {
      event.stopPropagation();
      list.classList.add("hidden");
      input.setAttribute("aria-expanded", "false");
    } else if (event.key === "ArrowDown" || event.key === "ArrowUp") {
      event.preventDefault();
      const current = options.findIndex((option) => option.classList.contains("selected"));
      const delta = event.key === "ArrowDown" ? 1 : -1;
      const next = current < 0 ? (delta > 0 ? 0 : options.length - 1) :
        (current + delta + options.length) % options.length;
      options.forEach((option, index) => option.classList.toggle("selected", index === next));
    } else if (event.key === "Enter") {
      const selected = options.find((option) => option.classList.contains("selected"));
      if (selected) {
        event.preventDefault();
        selected.click();
      }
    }
  });
}

function bindContactEvents() {
  $("#contact-close").addEventListener("click", closeContactEditor);
  $("#contact-form").addEventListener("submit", async (event) => {
    event.preventDefault();
    try {
      const contact = {
        id: state.contactEditorId || "",
        name: $("#contact-name").value,
        email: $("#contact-email").value,
        phone: $("#contact-phone").value,
        notes: $("#contact-notes").value,
      };
      if (state.contactEditorGoogle) {
        await call("save_google_contact", {contact, original: state.contactOriginal});
      } else {
        await call("save_contact", {contact});
      }
      await refreshContacts();
      closeContactEditor();
      updateContactViews();
      toast("Kontakt zapisany");
    } catch (error) {
      toast(errorText(error), "error");
    }
  });
  $("#contact-delete").addEventListener("click", async (event) => {
    if (event.currentTarget.textContent !== "Potwierdź usunięcie") {
      event.currentTarget.textContent = "Potwierdź usunięcie";
      return;
    }
    try {
      await call(state.contactEditorGoogle ? "delete_google_contact" : "delete_contact", {
        id: state.contactEditorId,
      });
      await refreshContacts();
      closeContactEditor();
      updateContactViews();
      toast("Kontakt usunięty");
    } catch (error) {
      toast(errorText(error), "error");
    }
  });
  bindRecipientSuggestions($("#compose-to"), $("#contact-suggestions"));
  bindRecipientSuggestions($("#compose-cc"), $("#cc-suggestions"));
}
