/* QuickLaunch: Oberfläche */
(function () {
  "use strict";

  const inv = window.__TAURI__.core.invoke;
  const listen = window.__TAURI__.event.listen;
  const $ = (s) => document.querySelector(s);

  // ---------- Elemente ----------
  const ql = $("#ql");
  const q = $("#q");
  const list = $("#list");
  const form = $("#form");
  const fn = $("#fn");
  const fs = $("#fs");
  const setEl = $("#settings");
  const shortBox = $("#s-short");
  const shortNote = $("#s-short-note");
  const engineBox = $("#s-engine");
  const sSuggest = $("#s-suggest");
  const sAuto = $("#s-auto");
  const sFolders = $("#s-folders");
  const upd = $("#upd");
  const toastEl = $("#toast");
  const FN_PLACEHOLDER = fn.placeholder;

  // ---------- Konstanten ----------
  const GL = {
    calc: "", web: "", search: "", auto: "",
    sys: "", hint: "", folder: "", file: "",
    app: "", settings: "",
  };

  const WEBS = [
    ["YouTube", "https://www.youtube.com"],
    ["GitHub", "https://github.com"],
    ["Google", "https://www.google.com"],
    ["Google Maps", "https://maps.google.com"],
  ];

  const ENGINES = {
    google: { name: "Google", url: "https://www.google.com/search?q=" },
    ddg: { name: "DuckDuckGo", url: "https://duckduckgo.com/?q=" },
    bing: { name: "Bing", url: "https://www.bing.com/search?q=" },
    ecosia: { name: "Ecosia", url: "https://www.ecosia.org/search?q=" },
  };

  const SHORTCUTS = [
    "Alt+Space", "Ctrl+Space", "Ctrl+Alt+Space",
    "Alt+Shift+Space", "Ctrl+Shift+Space", "Win+Alt+Space",
  ];

  const DEFAULT_AUTOS = [
    { n: "school", s: ["Chrome öffnen", "https://www.google.com", "Visual Studio Code öffnen"] },
    { n: "gaming", s: ["Discord öffnen", "Spotify öffnen"] },
  ];

  const ICON_KINDS = ["app", "file", "folder"];
  const PATH_RE = /^[a-zA-Z]:\\/;

  // ---------- Zustand ----------
  let settings = { shortcut: "Alt+Space", engine: "google", suggest: false, folders: [] };
  let autostart = false;
  let active = "";
  let autos = [];
  let res = [];
  let sel = -1;
  let seq = 0;
  let sugT = 0;
  let toastT = 0;
  let lh = 0;       // aktuelle Listenhöhe
  let hold = 0;     // Mindesthöhe während des Tippens (kein Zucken)
  let inst = false; // erster Frame ohne Animation
  let closing = false;
  let updInfo = null;
  let VER = "";
  let draft = { shortcut: "", engine: "" };
  const icons = {};

  const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

  function el(tag, cls, text) {
    const e = document.createElement(tag);
    if (cls) e.className = cls;
    if (text != null) e.textContent = text;
    return e;
  }

  function toast(text) {
    toastEl.textContent = text;
    toastEl.classList.add("on");
    clearTimeout(toastT);
    toastT = setTimeout(() => toastEl.classList.remove("on"), 1600);
  }

  async function copy(text) {
    try {
      await navigator.clipboard.writeText(text);
    } catch (e) { /* ignorieren */ }
  }

  // ---------- Suche ----------

  // Trefferwert: 4 = Anfang, 3 = enthalten, 1 = Buchstaben in Reihenfolge
  function score(needle, text) {
    if (!needle) return 1;
    const t = text.toLowerCase();
    if (t.startsWith(needle)) return 4;
    if (t.includes(needle)) return 3;
    let i = 0;
    for (let k = 0; k < t.length && i < needle.length; k++) {
      if (t[k] === needle[i]) i++;
    }
    return i === needle.length ? 1 : 0;
  }

  function commands() {
    return [
      {
        act: "settings", glyph: GL.settings, name: "Einstellungen",
        sub: "Tastenkürzel, Suchmaschine, Ordner",
        keys: ["einstellungen", "settings", "optionen"],
      },
      {
        act: "new", glyph: GL.auto, name: "Neue Automation anlegen",
        sub: "Mehrere Schritte mit einem Wort starten",
        keys: ["neu", "new", "automation", "befehl"],
      },
      {
        act: "update", glyph: GL.sys,
        name: updInfo ? "Update auf v" + updInfo.version + " installieren" : "Nach Updates suchen",
        sub: "Version " + VER,
        keys: ["update", "aktualisieren"],
      },
      {
        act: "rescan", glyph: GL.sys, name: "Index neu aufbauen",
        sub: "Dateien und Apps neu einlesen",
        keys: ["index", "scan", "neu"],
      },
      {
        act: "quit", glyph: GL.sys, name: "QuickLaunch beenden",
        sub: "Programm schließen",
        keys: ["exit", "beenden", "quit"],
      },
    ].map((c) => ({ kind: "sys", tag: "System", ...c }));
  }

  // Bewertung eines Befehls für die jeweilige Suchart
  function commandScore(c, low, mode) {
    if (mode === ">") {
      if (!low) return 2;
      const s = Math.max(score(low, c.name), ...c.keys.map((k) => score(low, k)));
      return s ? s + 1 : 0;
    }
    if (low.length < 2) return 0;
    if (c.keys.includes(low)) return 5;
    const hit = c.keys.some((k) => k.startsWith(low)) || c.name.toLowerCase().startsWith(low);
    return hit ? 4.3 : 0;
  }

  function newAutoItem(s) {
    return {
      kind: "sys", act: "new", glyph: GL.auto, tag: "Automation",
      name: "Neue Automation anlegen", sub: "Mehrere Schritte mit einem Wort starten", s,
    };
  }

  function launchItem(r) {
    return { kind: r.kind, id: r.id, path: r.path };
  }

  async function build() {
    clearTimeout(sugT);
    const tok = ++seq;
    let mode = "all";
    let v = q.value.trim();
    if (v && ">@#!".includes(v[0])) {
      mode = v[0];
      v = v.slice(1).trim();
    }
    const low = v.toLowerCase();
    const searchable = mode === "all" || mode === "@" || mode === "#";

    // Rechner und Suche laufen parallel
    const [calcVal, found] = await Promise.all([
      mode === "all" && v ? inv("calc", { expr: v }).catch(() => null) : null,
      searchable ? inv("search", { q: v, mode }).catch(() => []) : [],
    ]);
    if (tok !== seq) return;

    let out = [];

    // Automationen
    if ((mode === "all" && v) || mode === "!") {
      for (const a of autos) {
        const s = score(low, a.n);
        if (s) {
          out.push({ kind: "auto", tag: "Automation", name: a.n, sub: a.s.length + " Schritte", steps: a.s, s: s + 0.2 });
        }
      }
    }
    if (mode === "!") {
      if (low.startsWith("neu")) out.push(newAutoItem(9));
      else if (!low) out.push(newAutoItem(0.1));
    }

    // Befehle
    if (mode === ">" || mode === "all") {
      for (const c of commands()) {
        const s = commandScore(c, low, mode);
        if (s) out.push({ ...c, s });
      }
    }

    // Web-Kürzel
    if ((mode === "all" && v) || mode === ">") {
      for (const [name, url] of WEBS) {
        const s = score(low, name);
        if (s) out.push({ kind: "web", tag: "Web", name, sub: url.replace("https://", ""), url, s });
      }
    }

    out = out.concat(found);
    out.sort((a, b) => b.s - a.s);

    // Rechner ganz oben
    const num = typeof calcVal === "number" && isFinite(calcVal) ? calcVal : null;
    if (num !== null) {
      out.unshift({
        kind: "calc", tag: "Rechner", big: true, val: num,
        name: num.toLocaleString("de-DE", { maximumFractionDigits: 10 }),
        sub: v + " · Enter kopiert",
      });
    }
    out = out.slice(0, mode === "all" ? 6 : 9);

    // Pfade und Web
    const isPath = PATH_RE.test(v);
    if (isPath) {
      out.unshift({ kind: "folder", tag: "Pfad", name: v, sub: "Direkt öffnen", path: v });
    }
    if (mode === "all" && v && !isPath) {
      if (/^[\w-]+(\.[\w-]+)+(\/\S*)?$/.test(v)) {
        out.push({
          kind: "web", tag: "Website", name: "Öffnen: " + v, sub: "Direkt im Browser",
          url: /^https?:\/\//.test(v) ? v : "https://" + v,
        });
      }
      out.push({ kind: "search", tag: "Websuche", name: "Im Web suchen: " + v, sub: engine().name, q: v });
    }

    // Leere Ergebnisse
    if (!out.length) {
      out.push(
        mode === "all" && !v
          ? { kind: "info", name: "Tippe, um zu suchen", sub: "> Befehle · @ Apps · # Dateien · ! Automationen" }
          : { kind: "info", name: "Nichts gefunden", sub: "Tipp: „>“ zeigt alle Befehle, „!neu“ legt eine Automation an." }
      );
    }

    res = out;
    sel = res.findIndex((r) => r.kind !== "info");
    draw();

    // Vorschläge (verzögert, nur wenn erlaubt)
    if (settings.suggest && mode === "all" && v.length > 1 && num === null && !isPath) {
      sugT = setTimeout(() => addSuggestions(v, tok), 160);
    }
  }

  async function addSuggestions(v, tok) {
    let words;
    try {
      words = await inv("suggest", { q: v });
    } catch (e) {
      return;
    }
    if (tok !== seq || !Array.isArray(words)) return;
    words
      .filter((x) => x.toLowerCase() !== v.toLowerCase())
      .slice(0, 3)
      .forEach((x) => res.push({ kind: "search", tag: "Vorschlag", name: x, sub: engine().name, q: x }));
    draw();
  }

  function engine() {
    return ENGINES[settings.engine] || ENGINES.google;
  }

  // ---------- Darstellung ----------

  function draw() {
    list.replaceChildren();
    res.forEach((r, i) => list.appendChild(makeItem(r, i)));
    fit();
    mark();
  }

  function makeItem(r, i) {
    const info = r.kind === "info";
    const d = el("div", "it" + (info ? " info" : ""));
    d.id = "o" + i;
    d.setAttribute("role", "option");
    if (info) d.setAttribute("aria-disabled", "true");

    const ic = el("div", "ic");
    const nm = el("div", "nm");
    nm.append(el("b", r.big ? "big" : "", r.name), el("span", "", r.sub || ""));
    d.append(ic, nm);
    setIcon(ic, r);

    if (r.kind === "auto") d.appendChild(makeDelete(r));
    if (r.tag) d.appendChild(el("span", "tag", r.tag));

    if (!info) {
      d.addEventListener("mousemove", () => {
        if (sel !== i) {
          sel = i;
          mark();
        }
      });
      d.addEventListener("click", () => run(r));
    }
    return d;
  }

  // Löschen erst nach zweitem Klick ("Löschen?")
  function makeDelete(r) {
    const x = el("button", "del", "×");
    x.type = "button";
    x.title = "Löschen";
    x.setAttribute("aria-label", "Automation löschen");
    x.addEventListener("click", (e) => {
      e.stopPropagation();
      if (!x.classList.contains("armed")) {
        x.classList.add("armed");
        x.textContent = "Löschen?";
        return;
      }
      delAuto(r.name);
    });
    x.addEventListener("mouseleave", () => disarm(x));
    return x;
  }

  function disarm(x) {
    x.classList.remove("armed");
    x.textContent = "×";
  }

  function setGlyph(ic, r) {
    ic.className = "ic gl";
    ic.replaceChildren(el("span", "g", r.glyph || GL[r.kind] || GL.file));
  }

  function setPic(ic, url) {
    const im = new Image();
    im.alt = "";
    im.src = url;
    ic.className = "ic";
    ic.replaceChildren(im);
  }

  // Zuerst Symbol-Schrift, echtes Icon wird nachgeladen
  function setIcon(ic, r) {
    if (r.kind === "info") {
      setGlyph(ic, { kind: "hint" });
      return;
    }
    const key = r.kind === "app" ? "shell:AppsFolder\\" + r.id : r.path;
    if (!ICON_KINDS.includes(r.kind) || !key) {
      setGlyph(ic, r);
      return;
    }
    if (icons[key]) {
      setPic(ic, icons[key]);
      return;
    }
    setGlyph(ic, r);
    inv("icon", { key, persist: r.kind === "app" })
      .then((url) => {
        if (url) {
          icons[key] = url;
          setPic(ic, url);
        }
      })
      .catch(() => {});
  }

  function mark() {
    list.querySelectorAll(".del.armed").forEach(disarm);
    [...list.children].forEach((c, i) => {
      c.classList.toggle("sel", i === sel);
      c.setAttribute("aria-selected", i === sel ? "true" : "false");
    });
    const c = list.children[sel];
    if (c) {
      q.setAttribute("aria-activedescendant", c.id);
      const top = c.offsetTop;
      const bottom = top + c.offsetHeight;
      if (top < list.scrollTop) list.scrollTop = top - 8;
      else if (bottom > list.scrollTop + list.clientHeight) list.scrollTop = bottom - list.clientHeight + 8;
    } else {
      q.removeAttribute("aria-activedescendant");
    }
  }

  function move(step) {
    let i = sel;
    do {
      i += step;
    } while (i >= 0 && i < res.length && res[i].kind === "info");
    if (i >= 0 && i < res.length) {
      sel = i;
      mark();
    }
  }

  // Listenhöhe animiert anpassen
  function fit() {
    if (list.hidden) return;
    list.style.transition = "none";
    list.style.height = "auto";
    const cap = form.hidden ? 460 : 200;
    let h = Math.min(list.scrollHeight, cap);
    if (q.value.trim()) {
      h = Math.min(Math.max(h, hold), cap);
      hold = h;
    } else {
      hold = 0;
    }
    if (inst) {
      list.style.height = h + "px";
      lh = h;
      return;
    }
    list.style.height = lh + "px";
    void list.offsetHeight;
    list.style.transition = "";
    list.style.height = h + "px";
    lh = h;
  }

  // ---------- Fenster ----------

  function closeAnim() {
    if (closing) return;
    closing = true;
    ql.classList.remove("in", "first");
    ql.classList.add("out");
    setTimeout(() => inv("hide_window"), 130);
  }

  // ---------- Update ----------

  function setUpd() {
    upd.textContent = "";
    if (updInfo) {
      const dot = el("i", "", "●");
      upd.append(dot, document.createTextNode(" Update auf v" + updInfo.version));
      upd.className = "upd has";
      upd.title = "Jetzt installieren";
    } else {
      upd.textContent = "v" + VER;
      upd.className = "upd";
      upd.title = "Nach Updates suchen";
    }
  }

  // Gibt die Update-Info zurueck, null wenn aktuell, oder wirft bei Netzwerkfehlern
  async function checkUpd(force) {
    try {
      updInfo = (await inv("check_update", { force })) || null;
    } catch (e) {
      setUpd();
      throw e;
    }
    setUpd();
    return updInfo;
  }

  async function doUpdate() {
    if (updInfo) {
      upd.className = "upd";
      upd.textContent = "Lade herunter…";
      try {
        await inv("install_update");
      } catch (e) {
        upd.textContent = "Update fehlgeschlagen";
        setTimeout(setUpd, 4000);
      }
      return;
    }
    upd.textContent = "Suche…";
    try {
      const found = await checkUpd(true);
      if (!found) {
        upd.textContent = "Aktuell ✓";
        setTimeout(setUpd, 2500);
      }
    } catch (e) {
      upd.textContent = "Keine Verbindung";
      setTimeout(setUpd, 2500);
    }
  }

  // ---------- Automationen ----------

  function validAutos(a) {
    return Array.isArray(a)
      ? a.filter((x) => x && typeof x.n === "string" && Array.isArray(x.s))
      : null;
  }

  async function saveAutos() {
    try {
      await inv("set_autos", { autos });
    } catch (e) {
      toast("Speichern fehlgeschlagen");
    }
  }

  // Aus Datei laden; beim ersten Start alte localStorage-Daten übernehmen
  async function loadAutos() {
    let a = null;
    try {
      a = await inv("get_autos");
    } catch (e) { /* ignorieren */ }
    if (a) {
      autos = validAutos(a) || [];
      return;
    }
    let old = null;
    try {
      old = validAutos(JSON.parse(localStorage.getItem("ql_auto") || "null"));
    } catch (e) { /* ignorieren */ }
    autos = old || JSON.parse(JSON.stringify(DEFAULT_AUTOS));
    await saveAutos();
  }

  async function delAuto(name) {
    autos = autos.filter((a) => a.n !== name);
    await saveAutos();
    build();
  }

  async function runStep(s) {
    const wait = s.match(/^(?:warte|wait)\s+(\d+(?:[.,]\d+)?)$/i);
    if (wait) {
      await sleep(parseFloat(wait[1].replace(",", ".")) * 1000);
      return;
    }
    if (/^https?:\/\//i.test(s)) {
      await inv("open_url", { url: s });
      return;
    }
    if (PATH_RE.test(s)) {
      await inv("launch", { item: { kind: "folder", path: s } });
      return;
    }
    const name = s
      .replace(/^(öffne|starte|open|start)\s+/i, "")
      .replace(/\s+(öffnen|starten|open|start)$/i, "")
      .trim();
    const hits = await inv("search", { q: name, mode: "@" });
    const hit = hits.find((h) => h.name.toLowerCase() === name.toLowerCase()) || hits[0];
    if (hit) await inv("launch", { item: launchItem(hit) });
  }

  // Schritte nacheinander, mit Pause dazwischen
  async function runSteps(steps) {
    for (let i = 0; i < steps.length; i++) {
      if (i) await sleep(400);
      try {
        await runStep(String(steps[i]).trim());
      } catch (e) { /* nächster Schritt */ }
    }
  }

  // ---------- Aktionen ----------

  function run(r) {
    if (!r || r.kind === "info") return;
    switch (r.kind) {
      case "calc":
        copy(r.val.toLocaleString("de-DE", { useGrouping: false, maximumFractionDigits: 10 }));
        break;
      case "web":
        inv("open_url", { url: r.url }).catch(() => {});
        break;
      case "search":
        inv("open_url", { url: engine().url + encodeURIComponent(r.q) }).catch(() => {});
        break;
      case "auto":
        runSteps(r.steps);
        break;
      case "sys":
        runSys(r);
        return;
      default:
        inv("launch", { item: launchItem(r) }).catch(() => {});
    }
    closeAnim();
  }

  function runSys(r) {
    switch (r.act) {
      case "settings":
        openSettings();
        break;
      case "new":
        openForm();
        break;
      case "update":
        doUpdate();
        closeAnim();
        break;
      case "rescan":
        inv("rescan").catch(() => {});
        toast("Index wird neu aufgebaut");
        setTimeout(closeAnim, 900);
        break;
      case "quit":
        inv("quit");
        break;
    }
  }

  // Strg+Enter / Strg+Umschalt+Enter / Strg+Umschalt+C
  function runAlt(r, how) {
    if (!r || r.kind === "info") return;
    if (how === "reveal" && r.path) {
      inv("reveal", { path: r.path }).catch(() => {});
      closeAnim();
    } else if (how === "admin" && (r.kind === "app" || r.kind === "file")) {
      inv("launch_admin", { item: launchItem(r) }).then(
        () => closeAnim(),
        () => toast("Start als Administrator abgebrochen")
      );
    } else if (how === "copy" && r.path) {
      copy(r.path);
      toast("Pfad kopiert");
    }
  }

  // ---------- Panels ----------

  function panelOpen() {
    return !form.hidden || !setEl.hidden;
  }

  function closePanels() {
    form.hidden = true;
    setEl.hidden = true;
    list.hidden = false;
    fit();
  }

  function openForm() {
    closePanels();
    fn.placeholder = FN_PLACEHOLDER;
    form.hidden = false;
    fn.focus();
    fit();
  }

  function openSettings() {
    closePanels();
    draft = { shortcut: settings.shortcut, engine: settings.engine };
    sSuggest.checked = !!settings.suggest;
    sAuto.checked = !!autostart;
    sFolders.value = (settings.folders || []).join("\n");
    renderChips();
    renderNote();
    list.hidden = true;
    setEl.hidden = false;
  }

  function shortLabel(s) {
    return s
      .split("+")
      .map((p) => ({ Ctrl: "Strg", Shift: "Umschalt", Space: "Leertaste" }[p] || p))
      .join("+");
  }

  function renderNote() {
    shortNote.className = "note";
    shortNote.textContent = "";
    if (active === settings.shortcut) return;
    shortNote.classList.add("warn");
    shortNote.textContent =
      "„" + shortLabel(settings.shortcut) + "“ ist von einem anderen Programm belegt. " +
      (active ? "Aktiv ist derzeit „" + shortLabel(active) + "“." : "Derzeit ist kein Kürzel aktiv.");
  }

  function chipGroup(box, options, key) {
    box.replaceChildren();
    for (const [value, label] of options) {
      const b = el("button", "", label);
      b.type = "button";
      b.setAttribute("role", "radio");
      b.setAttribute("aria-checked", String(draft[key] === value));
      b.addEventListener("click", () => {
        draft[key] = value;
        box.querySelectorAll("button").forEach((x) => x.setAttribute("aria-checked", String(x === b)));
      });
      box.appendChild(b);
    }
  }

  function renderChips() {
    const keys = SHORTCUTS.includes(settings.shortcut) ? SHORTCUTS : [settings.shortcut, ...SHORTCUTS];
    chipGroup(shortBox, keys.map((s) => [s, shortLabel(s)]), "shortcut");
    chipGroup(engineBox, Object.entries(ENGINES).map(([k, e]) => [k, e.name]), "engine");
  }

  async function saveSettings() {
    const next = {
      shortcut: draft.shortcut,
      engine: draft.engine,
      suggest: sSuggest.checked,
      folders: sFolders.value.split("\n").map((x) => x.trim()).filter(Boolean),
    };
    try {
      const r = await inv("save_settings", { settings: next, autostart: sAuto.checked });
      settings = r.settings;
      autostart = r.autostart;
      active = r.active;
    } catch (e) {
      toast("Speichern fehlgeschlagen");
      return;
    }
    toast("Gespeichert");
    if (active !== settings.shortcut) {
      // Kürzel nicht registrierbar: Warnung weiter zeigen
      renderChips();
      renderNote();
      return;
    }
    closePanels();
    q.focus();
    build();
  }

  async function loadSettings() {
    try {
      const r = await inv("get_settings");
      settings = r.settings;
      autostart = r.autostart;
      active = r.active;
      if (r.version) VER = r.version;
    } catch (e) { /* Standardwerte bleiben */ }
  }

  function submitForm(e) {
    e.preventDefault();
    const n = fn.value.trim().toLowerCase();
    const s = fs.value.split("\n").map((x) => x.trim()).filter(Boolean);
    if (!n || !s.length) {
      fn.placeholder = "Name und mindestens ein Schritt nötig";
      return;
    }
    autos = autos.filter((a) => a.n !== n);
    autos.push({ n, s });
    saveAutos();
    fn.value = "";
    fs.value = "";
    closePanels();
    q.value = "!";
    q.focus();
    build();
  }

  // ---------- Ereignisse ----------

  q.addEventListener("input", () => {
    if (panelOpen()) closePanels();
    build();
  });

  document.addEventListener("keydown", (e) => {
    if (e.key === "Escape") {
      e.preventDefault();
      if (panelOpen()) {
        closePanels();
        q.focus();
      } else {
        closeAnim();
      }
      return;
    }
    const a = document.activeElement;
    const inPanel = (!form.hidden && form.contains(a)) || (!setEl.hidden && setEl.contains(a));
    if (inPanel || list.hidden) return;

    if (e.key === "ArrowDown") {
      e.preventDefault();
      move(1);
    } else if (e.key === "ArrowUp") {
      e.preventDefault();
      move(-1);
    } else if (e.key === "Enter" && a === q) {
      e.preventDefault();
      const r = res[sel];
      if (e.ctrlKey && e.shiftKey) runAlt(r, "admin");
      else if (e.ctrlKey) runAlt(r, "reveal");
      else run(r);
    } else if (e.ctrlKey && e.shiftKey && e.key.toLowerCase() === "c") {
      e.preventDefault();
      runAlt(res[sel], "copy");
    }
  });

  document.querySelectorAll("[data-p]").forEach((b) => {
    b.addEventListener("click", () => {
      closePanels();
      q.value = b.dataset.p;
      q.focus();
      build();
    });
  });

  $("#nb").addEventListener("click", () => {
    if (!form.hidden) closePanels();
    else openForm();
  });

  $("#sb").addEventListener("click", () => {
    if (!setEl.hidden) closePanels();
    else openSettings();
  });

  document.querySelectorAll(".cancel").forEach((b) => {
    b.addEventListener("click", () => {
      closePanels();
      q.focus();
    });
  });

  form.addEventListener("submit", submitForm);
  setEl.addEventListener("submit", (e) => {
    e.preventDefault();
    saveSettings();
  });

  upd.addEventListener("click", doUpdate);

  document.body.addEventListener("mousedown", (e) => {
    if (!ql.contains(e.target)) closeAnim();
  });

  listen("prepare", () => {
    closing = false;
    inst = true;
    ql.className = "";
    q.value = "";
    closePanels();
    list.style.transition = "none";
    list.style.height = "0px";
    lh = 0;
    hold = 0;
    build().then(() => {
      requestAnimationFrame(() => requestAnimationFrame(() => inv("ready")));
    });
  });

  listen("open", () => {
    checkUpd(false).catch(() => {});
    ql.classList.add("in", "first");
    q.focus();
    inst = false;
    setTimeout(() => ql.classList.remove("first"), 520);
  });

  listen("close", closeAnim);

  // ---------- Start ----------

  async function init() {
    inv("version").then((v) => {
      VER = v;
      setUpd();
    }).catch(() => {});
    checkUpd(false).catch(() => {});
    await Promise.all([loadSettings(), loadAutos()]);
    build();
  }

  init();
})();
