// drevo browser - minimal Cytoscape.js front-end driving the existing
// Phase 8 HTTP API. Phase 15 task `00092`.
//
// Wire shape (defined in src/api.rs):
//   GET  /                       → ServerInfo { name, version, ... }
//   POST /search/fts             → { query, limit } → [{ node, score }]
//   GET  /nodes/{id}             → Node
//   GET  /nodes/{id}/subgraph    → { nodes: [Node], edges: [Edge] }
//
// Everything is plain ES2017 - no module bundler, no transpile step.

(function () {
  "use strict";

  // ── State ───────────────────────────────────────────────────────────
  /** @type {cytoscape.Core | null} */
  let cy = null;
  let currentRootId = null;
  let lastResults = []; // Array of { node, score }
  // Selected database (task: multi-database catalog). Every API call carries
  // it in the `X-Drevo-Database` header; `drevo` is the built-in default database.
  let currentDb = "drevo";

  // Double-tap detection (task 00093): Cytoscape core emits no native
  // double-tap, so we fold two taps on the same node within this many
  // milliseconds into an "expand" gesture.
  const DOUBLE_TAP_MS = 300;
  let lastTapId = null;
  let lastTapAt = 0;

  // ── DOM refs ────────────────────────────────────────────────────────
  const $form = document.getElementById("search-form");
  const $input = document.getElementById("search-input");
  const $historyToggle = document.getElementById("history-toggle");
  const $historyMenu = document.getElementById("history-menu");
  const $askButton = document.getElementById("ask-button");
  const $results = document.getElementById("results-list");
  const $serverInfo = document.getElementById("server-info");
  const $inspectorBody = document.getElementById("inspector-body");
  const $statusText = document.getElementById("status-text");
  const $stopRequest = document.getElementById("stop-request");
  const $tooltip = document.getElementById("cy-tooltip");
  const $nodeLimit = document.getElementById("node-limit");
  const $viewTabs = document.getElementById("view-tabs");
  const $cyBox = document.getElementById("cy");
  const $nodeMenu = document.getElementById("node-menu");
  const $tableView = document.getElementById("table-view");
  const $jsonView = document.getElementById("json-view");
  const $viewMeta = document.getElementById("view-meta");
  const $copyCsv = document.getElementById("copy-csv");
  const $graphRefresh = document.getElementById("graph-refresh");
  const $graphLive = document.getElementById("graph-live");
  const Live = window.DrevoLiveRefresh;
  const $kindChips = document.getElementById("kind-chips");
  const $kindFilter = document.getElementById("kind-filter");
  const $colorBy = document.getElementById("color-by");
  const $colorLegend = document.getElementById("color-legend");
  const $kindMore = document.getElementById("kind-more");
  const $typeChips = document.getElementById("type-chips");
  const $themeToggle = document.getElementById("theme-toggle");
  const $dbSelect = document.getElementById("db-select");
  const $dbNew = document.getElementById("db-new");
  const $dbAccess = document.getElementById("db-access");
  const DbAccess = window.DrevoDbAccess;
  // The last GET /databases answer: names, default, each one's access.
  let databasesInfo = null;
  const $storageToggle = document.getElementById("storage-toggle");
  const $storageModal = document.getElementById("storage-modal");
  const $storageClose = document.getElementById("storage-close");
  const $storageBody = document.getElementById("storage-body");
  const $storageBackup = document.getElementById("storage-backup");
  const $storageShrink = document.getElementById("storage-shrink");
  const $storageBenchRun = document.getElementById("storage-bench-run");
  const $storageBench = document.getElementById("storage-bench");
  const $storageTransactions = document.getElementById("storage-transactions-list");
  const TxView = window.DrevoTransactionsView;
  const $storageBackups = document.getElementById("storage-backups-list");
  const $storageBackupFull = document.getElementById("storage-backup-full");
  const $storageBackupIncr = document.getElementById("storage-backup-incremental");
  const BackupsView = window.DrevoBackupsView;
  // Settings panel (embeddings config).
  const $settingsToggle = document.getElementById("settings-toggle");
  const $settingsModal = document.getElementById("settings-modal");
  const $settingsClose = document.getElementById("settings-close");
  const $settingsRefresh = document.getElementById("settings-refresh");
  const $embStatus = document.getElementById("settings-embeddings-status");
  const $embUpstream = document.getElementById("settings-embeddings-upstream");
  const $embKey = document.getElementById("settings-embeddings-key");
  const $embModel = document.getElementById("settings-embeddings-model");
  const $embSave = document.getElementById("settings-embeddings-save");
  const $embMsg = document.getElementById("settings-embeddings-msg");
  const $t2cStatus = document.getElementById("settings-text2cypher-status");
  const $t2cUpstream = document.getElementById("settings-text2cypher-upstream");
  const $t2cKey = document.getElementById("settings-text2cypher-key");
  const $t2cModel = document.getElementById("settings-text2cypher-model");
  const $t2cSave = document.getElementById("settings-text2cypher-save");
  const $t2cMsg = document.getElementById("settings-text2cypher-msg");
  const $slowStatus = document.getElementById("settings-slowquery-status");
  const $slowMs = document.getElementById("settings-slowquery-ms");
  const $slowSave = document.getElementById("settings-slowquery-save");
  const $slowMsg = document.getElementById("settings-slowquery-msg");

  // ── Graph overview state ─────────────────────────────────────────────
  // What the overview draws - every node and relationship with its kind,
  // title and small property values - is fetched once from /export/overview
  // and cached; large values (bodies, embeddings) stay on the server until
  // a node is opened in the inspector (#846). The on-load overview and the
  // kind-chip filters all render bounded
  // samples from this cache, so changing the node limit or switching
  // kinds never re-hits the network. The cache is re-fetched (via
  // `loadOverview`) after a graph write from this UI, on database switch,
  // and on demand via the Refresh control - so a mutation on the server
  // never leaves the view showing deleted/stale nodes and edges (#433).
  /** @type {{nodes: any[], edges: any[]} | null} */
  let graphCache = null;
  const degreeById = new Map(); // node id → degree (for top-N sampling)
  let activeKind = null; // null = all kinds
  // Whether the canvas shows the overview sample (not a query or search
  // result): live changes reload only the overview.
  let overviewShown = false;
  let kindsExpanded = false; // show every label chip, not just the top ones
  // Relationship types whose edges are not drawn (#858). Kept across
  // renders, cleared when the database changes.
  let hiddenTypes = new Set();

  // ── Dynamic node colour (task 00093) ────────────────────────────────
  // A handful of common kinds get curated, semantically-suggestive
  // colours; every other kind is hashed to a stable hue so any schema -
  // CBT journal, story, tasks, ERP, bug tracker - gets distinct,
  // repeatable node colours without a hard-coded palette per project.
  const CURATED_KIND_COLORS = {
    person: "#76e3a4",
    project: "#f5a623",
    task: "#bf6cf2",
    bug: "#f56565",
    entry: "#5bd1f9",
    character: "#f9c95b",
  };
  /** Map an arbitrary `kind` string to a stable hex colour. */
  function colorForKind(kind) {
    const key = (kind || "").toLowerCase();
    if (!key) return "#5b8df9"; // node-default (no kind)
    if (CURATED_KIND_COLORS[key]) return CURATED_KIND_COLORS[key];
    // FNV-1a-ish string hash → hue on the colour wheel. Fixed
    // saturation/lightness keeps every colour legible on the dark canvas.
    let h = 2166136261;
    for (let i = 0; i < key.length; i++) {
      h ^= key.charCodeAt(i);
      h = Math.imul(h, 16777619);
    }
    const hue = Math.abs(h) % 360;
    return `hsl(${hue}, 62%, 62%)`;
  }

  // ── Colour by: label or a property ─────────────────────────────────
  // Nodes are coloured by their label, or by a property picked in the left
  // rail (remembered per browser). A node without the property is grey.
  const COLOR_BY_KEY = "drevo.colorBy";
  const NO_VALUE_COLOR = "#6b7280";
  let colorBy = "kind";
  try {
    colorBy = localStorage.getItem(COLOR_BY_KEY) || "kind";
  } catch (_) {
    // Storage unavailable: start from the label.
  }

  function colorForValue(value) {
    return value === "" ? NO_VALUE_COLOR : colorForKind(value);
  }

  function nodeColor(raw) {
    return colorForValue(DrevoGraphMath.colorValue(raw || {}, colorBy));
  }

  // Offer the label plus the properties worth colouring the loaded graph by.
  function renderColorByOptions() {
    const keys = DrevoGraphMath.colorCandidates((graphCache && graphCache.nodes) || []);
    if (colorBy !== "kind" && !keys.includes(colorBy)) colorBy = "kind";
    $colorBy.innerHTML = "";
    for (const key of ["kind", ...keys]) {
      const opt = document.createElement("option");
      opt.value = key;
      opt.textContent = key === "kind" ? "label" : key;
      $colorBy.appendChild(opt);
    }
    $colorBy.value = colorBy;
  }

  // The legend of the values on the canvas; the label chips already show the
  // label colours, so it is hidden while colouring by label.
  function renderColorLegend() {
    $colorLegend.innerHTML = "";
    $colorLegend.hidden = colorBy === "kind" || !cy;
    if ($colorLegend.hidden) return;
    const raws = cy.nodes().map((n) => n.data("raw") || {});
    const { entries, more } = DrevoGraphMath.legendEntries(raws, colorBy);
    for (const [value, count] of entries) {
      const li = document.createElement("li");
      const swatch = document.createElement("span");
      swatch.className = "swatch";
      swatch.style.setProperty("--swatch", colorForValue(value));
      const name = document.createElement("span");
      name.textContent = value === "" ? `(no ${colorBy})` : value;
      const c = document.createElement("span");
      c.className = "count";
      c.textContent = String(count);
      li.append(swatch, name, c);
      $colorLegend.appendChild(li);
    }
    if (more > 0) {
      const li = document.createElement("li");
      li.className = "legend-more";
      li.textContent = `+${more} more`;
      $colorLegend.appendChild(li);
    }
  }

  function setColorBy(key) {
    colorBy = key;
    try {
      localStorage.setItem(COLOR_BY_KEY, key);
    } catch (_) {
      // Not remembered; the choice still applies to this page.
    }
    if (cy) cy.nodes().forEach((n) => n.data("color", nodeColor(n.data("raw"))));
    renderColorLegend();
  }

  // ── HTTP helpers ────────────────────────────────────────────────────
  // Every request names its target database so the server routes it to the
  // right redb file. Omitted for the `drevo` default to keep legacy URLs pristine.
  function dbHeader() {
    return currentDb && currentDb !== "drevo"
      ? { "X-Drevo-Database": currentDb }
      : {};
  }
  async function apiGet(path) {
    const r = await fetch(path, {
      headers: { Accept: "application/json", ...dbHeader() },
    });
    if (!r.ok) {
      throw new Error(`GET ${path} → ${r.status} ${r.statusText}`);
    }
    return r.json();
  }
  async function apiPost(path, body, signal) {
    const r = await fetch(path, {
      method: "POST",
      headers: {
        Accept: "application/json",
        "Content-Type": "application/json",
        ...dbHeader(),
      },
      body: JSON.stringify(body),
      signal,
    });
    if (!r.ok) {
      throw new Error(`POST ${path} → ${r.status} ${r.statusText}`);
    }
    return r.json();
  }

  // ── Status line ─────────────────────────────────────────────────────
  function status(text, kind) {
    $statusText.textContent = text;
    $statusText.className = "";
    if (kind === "error") {
      $statusText.classList.add("status-error");
      noteUiError(text);
    }
    if (kind === "ok") $statusText.classList.add("status-ok");
  }

  // ── Problem notifications + "Report a problem" (#552) ───────────────
  // Server problems arrive from GET /problems (polled incrementally); failed
  // UI requests are noted locally. Both become toasts, and both feed the
  // report the ⚑ button turns into a prefilled GitHub issue.
  const Report = window.DrevoReport;
  const $toasts = document.getElementById("toasts");
  const $reportToggle = document.getElementById("report-toggle");
  const $reportModal = document.getElementById("report-modal");
  const $reportClose = document.getElementById("report-close");
  const $reportNote = document.getElementById("report-note");
  const $reportBody = document.getElementById("report-body");
  const $reportShot = document.getElementById("report-shot");
  const $reportMsg = document.getElementById("report-msg");
  const $reportCopyShot = document.getElementById("report-copy-shot");
  const $reportDownload = document.getElementById("report-download");
  const $reportOpen = document.getElementById("report-open");
  const MAX_TOASTS = 5;
  const PROBLEM_POLL_MS = 5000;
  const uiErrors = []; // [{at, text}], newest last, at most 20
  let lastFailure = null; // {query, params, error, at} of the last failed Cypher
  let problemCursor = null; // `next` from GET /problems; null until the first poll
  let reportState = null; // {report, title, screenshot} while the dialog is open
  let reportBodyEdited = false;

  function nowIso() {
    return new Date().toISOString();
  }

  function noteUiError(text) {
    uiErrors.push({ at: nowIso(), text });
    if (uiErrors.length > 20) uiErrors.shift();
    pushToast({ kind: "error", title: text, detail: "" });
  }

  function pushToast({ kind, title, detail }) {
    if (!$toasts) return;
    // The same message twice in a row is one toast.
    const last = $toasts.lastElementChild;
    if (last && last.dataset.title === title) return;
    const toast = document.createElement("div");
    toast.className = `toast toast-${kind === "error" ? "error" : "warn"}`;
    toast.dataset.title = title;
    const text = document.createElement("div");
    text.className = "toast-text";
    const strong = document.createElement("strong");
    strong.textContent = title.length > 160 ? title.slice(0, 159) + "…" : title;
    text.appendChild(strong);
    if (detail) {
      const small = document.createElement("code");
      small.className = "toast-detail";
      small.textContent = detail.length > 200 ? detail.slice(0, 199) + "…" : detail;
      text.appendChild(small);
    }
    const report = document.createElement("button");
    report.type = "button";
    report.className = "toast-report";
    report.textContent = "Report…";
    report.addEventListener("click", () => openReport());
    const close = document.createElement("button");
    close.type = "button";
    close.className = "toast-close";
    close.setAttribute("aria-label", "Dismiss");
    close.textContent = "✕";
    close.addEventListener("click", () => toast.remove());
    toast.append(text, report, close);
    $toasts.appendChild(toast);
    while ($toasts.children.length > MAX_TOASTS) $toasts.firstElementChild.remove();
    // Warnings fade on their own; errors stay until dismissed.
    if (kind !== "error") setTimeout(() => toast.remove(), 15000);
  }

  async function pollProblems() {
    if (signedOut) return; // nothing to poll until someone signs in
    try {
      const since = problemCursor === null ? 0 : problemCursor;
      const r = await fetch(`/problems?since=${since}`, { headers: { Accept: "application/json" } });
      if (!r.ok) return;
      const data = await r.json();
      // Problems from before this page was opened are in the report, not toasts.
      if (problemCursor !== null) {
        for (const p of data.problems || []) pushToast(Report.toastFromProblem(p));
      }
      problemCursor = data.next;
    } catch (_) {
      // Server unreachable: loadServerInfo already reports that once.
    }
  }

  function setReportMsg(text, kind) {
    if (!$reportMsg) return;
    $reportMsg.hidden = !text;
    $reportMsg.textContent = text || "";
    $reportMsg.className = `settings-msg${kind === "error" ? " status-error" : kind === "ok" ? " status-ok" : ""}`;
  }

  function screenshotDataUri() {
    if (!cy) return null;
    try {
      const bg = getComputedStyle(document.body).backgroundColor || "#ffffff";
      return cy.png({ full: false, bg, maxWidth: 1600, maxHeight: 1200 });
    } catch (_) {
      return null;
    }
  }

  function renderReportBody() {
    if (!reportState || reportBodyEdited) return;
    const issue = Report.buildIssue({
      note: $reportNote ? $reportNote.value : "",
      report: reportState.report,
      lastFailure,
      uiErrors,
      userAgent: navigator.userAgent,
    });
    reportState.title = issue.title;
    $reportBody.value = issue.body;
  }

  async function openReport() {
    if (!$reportModal) return;
    reportBodyEdited = false;
    setReportMsg("Collecting the report…");
    $reportModal.hidden = false;
    $reportModal.setAttribute("aria-hidden", "false");
    const shot = screenshotDataUri();
    if ($reportShot) {
      $reportShot.hidden = !shot;
      if (shot) $reportShot.src = shot;
    }
    let report = {};
    try {
      const db = currentDb && currentDb !== "drevo" ? `?db=${encodeURIComponent(currentDb)}` : "";
      const r = await fetch(`/report${db}`, { headers: { Accept: "application/json" } });
      report = r.ok ? await r.json() : { error: `GET /report → ${r.status}` };
    } catch (e) {
      report = { error: `GET /report failed: ${e.message}` };
    }
    reportState = { report, title: "", screenshot: shot };
    renderReportBody();
    setReportMsg(
      shot
        ? "Click \"Open GitHub issue\": the screenshot is copied to your clipboard, paste it into the issue."
        : "No graph screenshot available.",
    );
    if ($reportNote) $reportNote.focus();
  }

  function closeReport() {
    if (!$reportModal) return;
    $reportModal.hidden = true;
    $reportModal.setAttribute("aria-hidden", "true");
  }

  async function copyScreenshot() {
    if (!reportState || !reportState.screenshot) return false;
    try {
      const blob = await (await fetch(reportState.screenshot)).blob();
      await navigator.clipboard.write([new ClipboardItem({ "image/png": blob })]);
      return true;
    } catch (_) {
      return false;
    }
  }

  function downloadReport() {
    if (!reportState) return;
    const full = {
      generated_at: nowIso(),
      issue: { title: reportState.title, body: $reportBody.value },
      server: reportState.report,
      ui: { last_failure: lastFailure, errors: uiErrors, user_agent: navigator.userAgent, database: currentDb },
      screenshot_png: reportState.screenshot,
    };
    const blob = new Blob([JSON.stringify(full, null, 2)], { type: "application/json" });
    const a = document.createElement("a");
    a.href = URL.createObjectURL(blob);
    a.download = `drevo-report-${full.generated_at.replace(/[:.]/g, "-")}.json`;
    document.body.appendChild(a);
    a.click();
    a.remove();
    setTimeout(() => URL.revokeObjectURL(a.href), 1000);
  }

  async function openIssue() {
    if (!reportState) return;
    const repo = (reportState.report && reportState.report.issue_repo) || "ice1x/drevo";
    let url;
    try {
      url = Report.issueUrl(repo, reportState.title || "Problem report", $reportBody.value);
    } catch (e) {
      setReportMsg(e.message, "error");
      return;
    }
    // Copy first: the click is the user gesture the clipboard API requires.
    const copied = await copyScreenshot();
    window.open(url, "_blank", "noopener");
    setReportMsg(
      copied
        ? "Issue opened in a new tab - paste the screenshot (Cmd/Ctrl+V) into it, and attach the downloaded report if the text was truncated."
        : "Issue opened in a new tab. The screenshot could not be copied; use \"Download report\" and attach it.",
      "ok",
    );
  }

  // ── Server info - top-right ────────────────────────────────────────
  async function loadServerInfo() {
    try {
      const info = await apiGet("/");
      const name = info.name || "drevo";
      const ver = info.version || "?";
      $serverInfo.textContent = `${name} v${ver}`;
      $serverInfo.title = `${name} v${ver}`; // full text when it is cut off
      setAskAvailability(info.text2cypher || null);
    } catch (e) {
      $serverInfo.textContent = "(disconnected)";
      status("Cannot reach drevo HTTP API at /. Is the server running?", "error");
    }
  }

  // ── Storage panel (bloat + keyspaces + backup) ─────────────────────
  // A read-only витрина over GET /storage/bloat and GET /storage/keyspaces.
  // shrink/compact are deliberately NOT one-click buttons here: redb holds
  // the live file open, so reclaiming space is an OFFLINE maintenance op (stop
  // the server, run `python -m drevo shrink`, swap, restart). The panel says so
  // rather than shipping an unsafe live-shrink.
  const KEYSPACE_LABELS = {
    node: "Nodes",
    edge: "Edges",
    fts: "Full-text index (nodes)",
    ftslen: "FTS doc lengths (nodes)",
    efts: "Full-text index (edges)",
    eftslen: "FTS doc lengths (edges)",
    vec: "Vector embeddings",
    prop: "Property index",
    out: "Adjacency (out)",
    in: "Adjacency (in)",
    node_uuid: "Node UUID index",
    edge_uuid: "Edge UUID index",
    node_title: "Node title index",
    node_kind: "Node kind index",
    edge_kind: "Edge kind index",
    updated: "Updated-at index",
  };

  function formatBytes(n) {
    if (n === null || n === undefined) return "-";
    if (n < 1024) return `${n} B`;
    const units = ["KiB", "MiB", "GiB", "TiB"];
    let v = n / 1024;
    let i = 0;
    while (v >= 1024 && i < units.length - 1) {
      v /= 1024;
      i++;
    }
    return `${v.toFixed(1)} ${units[i]}`;
  }

  function backupHref() {
    // The Db extractor accepts `?db=` for non-default databases (the download
    // anchor can't set the X-Drevo-Database header).
    return currentDb && currentDb !== "drevo"
      ? `/export/graphml?db=${encodeURIComponent(currentDb)}`
      : "/export/graphml";
  }

  function renderStorage(bloat, keyspaces) {
    // Where the active database keeps its values and relationships.
    const layout = DbAccess ? DbAccess.layoutText(databasesInfo, currentDb) : null;
    const rows = (keyspaces || [])
      .filter((k) => k.entries > 0)
      .map((k) => {
        const label = KEYSPACE_LABELS[k.prefix] || k.prefix;
        return `<tr>
          <td class="ks-name" title="${k.prefix}:">${label}</td>
          <td class="ks-num">${k.entries.toLocaleString()}</td>
          <td class="ks-num">${formatBytes(k.content_bytes)}</td>
        </tr>`;
      })
      .join("");
    const ratio =
      bloat.bloat_ratio === null || bloat.bloat_ratio === undefined
        ? "-"
        : `${bloat.bloat_ratio.toFixed(2)}×`;
    $storageBody.innerHTML = `
      <dl class="storage-stats">
        <div><dt>File on disk</dt><dd>${formatBytes(bloat.file_bytes)}</dd></div>
        <div><dt>Stored (records + indexes)</dt><dd>${formatBytes(bloat.stored_bytes)}</dd></div>
        <div><dt>Records only</dt><dd>${formatBytes(bloat.logical_bytes)}</dd></div>
        <div><dt>Indexes</dt><dd>${formatBytes(bloat.index_bytes)}</dd></div>
        <div><dt>Bloat ratio</dt><dd>${ratio}</dd></div>
        <div><dt>Nodes</dt><dd>${(bloat.node_count ?? 0).toLocaleString()}</dd></div>
        <div><dt>Edges</dt><dd>${(bloat.edge_count ?? 0).toLocaleString()}</dd></div>
        ${layout ? `<div><dt>Layout</dt><dd>${layout}</dd></div>` : ""}
      </dl>
      <h3 class="storage-subhead">Keyspaces (largest first)</h3>
      <table class="storage-keyspaces">
        <thead><tr><th>Keyspace</th><th>Rows</th><th>Content</th></tr></thead>
        <tbody>${rows || '<tr><td colspan="3">empty</td></tr>'}</tbody>
      </table>
      <p class="storage-note">
        <strong>Shrink</strong> rebuilds the database file in place to reclaim
        copy-on-write bloat - online, with no restart. The graph is copied
        verbatim (nothing migrates) and operations briefly pause while the file
        is swapped. Take a <strong>Backup</strong> first if you want a safety net.
      </p>`;
  }

  // The file size, bloat share and keyspace counts. What is on screen stays
  // until the answer arrives, so a reload after a change does not flicker.
  async function loadStorageStats() {
    try {
      const [bloat, ks] = await Promise.all([
        apiGet("/storage/bloat"),
        apiGet("/storage/keyspaces"),
      ]);
      renderStorage(bloat, ks.keyspaces || []);
    } catch (e) {
      $storageBody.innerHTML = `<p class="storage-error">Cannot load storage stats: ${e.message}</p>`;
    }
  }

  async function loadStorage() {
    $storageBody.innerHTML = '<p class="storage-loading">Loading storage stats…</p>';
    if ($storageBackup) $storageBackup.href = backupHref();
    await loadStorageStats();
    await Promise.all([loadTransactions(), loadBackups()]);
  }

  // While the panel is open its numbers follow the graph (#777): a change
  // on GET /events reloads the stats, a burst of changes reloads them once.
  // Transactions keep their own poll below; backups reload after a backup.
  const storageLive = Live.createLivePanel({ delayMs: 800, run: loadStorageStats });

  // ── Physical backups (POST /admin/backup, GET /admin/backups) ──────
  // The newest few backups in the server's backup directory, and buttons
  // for a full backup or one that continues the newest. Built with
  // textContent, so a backup's name never becomes markup.
  const BACKUPS_SHOWN = 5;
  let backups = [];

  function renderBackups(list, directory) {
    if (!$storageBackups) return;
    backups = list;
    $storageBackups.replaceChildren();
    if ($storageBackupIncr) $storageBackupIncr.disabled = list.length === 0;
    if (list.length === 0) {
      const p = document.createElement("p");
      p.className = "storage-note";
      p.textContent = directory
        ? `No backups in ${directory} yet.`
        : "No backups yet.";
      $storageBackups.append(p);
      return;
    }
    const table = document.createElement("table");
    table.className = "storage-keyspaces";
    const head = table.createTHead().insertRow();
    for (const h of ["Backup", "Taken", "Kind", "Databases", "Size"]) {
      const th = document.createElement("th");
      th.textContent = h;
      head.append(th);
    }
    const body = table.createTBody();
    for (const b of list.slice(0, BACKUPS_SHOWN)) {
      const s = BackupsView.summary(b);
      const tr = body.insertRow();
      const name = tr.insertCell();
      name.className = "ks-name";
      name.textContent = s.name;
      name.title = [directory ? `${directory}/${s.name}` : s.name, ...s.notes].join("\n");
      tr.insertCell().textContent = s.when ? s.when.toLocaleString() : "-";
      tr.insertCell().textContent = s.kind;
      const dbs = tr.insertCell();
      dbs.className = "ks-num";
      dbs.textContent = String(s.databases);
      const size = tr.insertCell();
      size.className = "ks-num";
      size.textContent = formatBytes(s.bytes);
    }
    $storageBackups.append(table);
    if (list.length > BACKUPS_SHOWN) {
      const p = document.createElement("p");
      p.className = "storage-note";
      p.textContent = `…and ${list.length - BACKUPS_SHOWN} older in ${directory || "the backup directory"}.`;
      $storageBackups.append(p);
    }
  }

  async function loadBackups() {
    if (!$storageBackups || !BackupsView) return;
    try {
      const answer = await apiGet(BackupsView.LIST_PATH);
      renderBackups(BackupsView.listFrom(answer), answer.directory);
    } catch (e) {
      backups = [];
      if ($storageBackupIncr) $storageBackupIncr.disabled = true;
      $storageBackups.replaceChildren();
      const p = document.createElement("p");
      p.className = "storage-error";
      p.textContent = `Cannot list backups: ${e.message}`;
      $storageBackups.append(p);
    }
  }

  async function takeBackup(kind) {
    if (!BackupsView) return;
    const request = BackupsView.backupRequest(kind, backups);
    if (request === null) {
      status("There is no backup to continue; take a full backup first.", "error");
      return;
    }
    const buttons = [$storageBackupFull, $storageBackupIncr].filter(Boolean);
    for (const b of buttons) b.disabled = true;
    status(kind === "incremental" ? `Backing up what changed since "${request.since}"…` : "Taking a full backup…");
    try {
      const done = await apiPost(BackupsView.BACKUP_PATH, request);
      const s = BackupsView.summary(done);
      status(`Backup "${s.name}" done: ${s.databases} database(s), ${formatBytes(s.bytes)} → ${done.path}`, "ok");
    } catch (e) {
      status(`Backup failed: ${e.message}`, "error");
    } finally {
      if ($storageBackupFull) $storageBackupFull.disabled = false;
      await loadBackups();
    }
  }

  // ── Running transactions (SHOW / TERMINATE TRANSACTIONS) ───────────
  // Listed while the Storage panel is open, refreshed every few seconds;
  // each row has a Terminate button. Built with textContent, so a query's
  // text never becomes markup.
  let txTimer = null;

  function renderTransactions(rows) {
    if (!$storageTransactions) return;
    $storageTransactions.replaceChildren();
    if (rows.length === 0) {
      const p = document.createElement("p");
      p.className = "storage-note";
      p.textContent = "Nothing else is running.";
      $storageTransactions.append(p);
      return;
    }
    const table = document.createElement("table");
    table.className = "storage-keyspaces storage-tx-table";
    const head = table.createTHead().insertRow();
    for (const h of ["Statement", "User", "Protocol", "Running for", ""]) {
      const th = document.createElement("th");
      th.textContent = h;
      head.append(th);
    }
    const body = table.createTBody();
    for (const t of rows) {
      const tr = body.insertRow();
      const query = tr.insertCell();
      query.className = "tx-query";
      query.textContent = TxView.queryLabel(t);
      query.title = `${t.id}${t.client ? " · " + t.client : ""}\n${t.query || ""}`;
      tr.insertCell().textContent = t.user || "-";
      tr.insertCell().textContent = t.protocol || "-";
      const elapsed = tr.insertCell();
      elapsed.className = "ks-num";
      elapsed.textContent = TxView.formatElapsed(t.elapsedMs);
      const action = tr.insertCell();
      const btn = document.createElement("button");
      btn.type = "button";
      btn.className = "storage-refresh tx-terminate";
      btn.textContent = t.status === "Terminated" ? "Stopping…" : "Terminate";
      btn.disabled = t.status === "Terminated";
      btn.title = `TERMINATE TRANSACTION '${t.id}'`;
      btn.addEventListener("click", () => terminateTransaction(t, btn));
      action.append(btn);
    }
    $storageTransactions.append(table);
  }

  async function loadTransactions() {
    if (!$storageTransactions || !TxView) return;
    try {
      const answer = await apiPost("/cypher", { query: TxView.SHOW_QUERY });
      renderTransactions(TxView.rowsFrom(answer));
    } catch (e) {
      $storageTransactions.replaceChildren();
      const p = document.createElement("p");
      p.className = "storage-error";
      p.textContent = `Cannot list transactions: ${e.message}`;
      $storageTransactions.append(p);
    }
  }

  async function terminateTransaction(t, btn) {
    const what = TxView.queryLabel(t, 80);
    if (!window.confirm(`Terminate this ${t.explicit ? "transaction" : "statement"}?\n\n${what}`)) {
      return;
    }
    btn.disabled = true;
    btn.textContent = "Stopping…";
    try {
      await apiPost("/cypher", TxView.terminateRequest(t.id));
    } catch (e) {
      status(`Terminate failed: ${e.message}`, "error");
    }
    await loadTransactions();
  }

  async function doShrink() {
    const label = currentDb || "drevo";
    if (
      !window.confirm(
        `Shrink database "${label}"?\n\nThe file is rebuilt in place to reclaim ` +
          `bloat. Operations pause briefly during the swap; no data is migrated. ` +
          `Consider taking a Backup first.`
      )
    ) {
      return;
    }
    if ($storageShrink) {
      $storageShrink.disabled = true;
      $storageShrink.textContent = "Shrinking…";
    }
    status(`Shrinking "${label}"… operations pause during the swap.`);
    try {
      const rep = await apiPost("/storage/shrink", {});
      const reclaimed = formatBytes(rep.bytes_reclaimed || 0);
      const before = formatBytes(rep.bytes_before);
      const after = formatBytes(rep.bytes_after);
      status(`Shrink done: ${before} → ${after} (${reclaimed} reclaimed).`, "ok");
      await loadStorage();
    } catch (e) {
      status(`Shrink failed: ${e.message}`, "error");
    } finally {
      if ($storageShrink) {
        $storageShrink.disabled = false;
        $storageShrink.textContent = "Shrink";
      }
      showAccess();
    }
  }

  async function doBenchmark() {
    if ($storageBenchRun) {
      $storageBenchRun.disabled = true;
      $storageBenchRun.textContent = "Running…";
    }
    status("Running benchmark… (writes use a throwaway in-memory DB)");
    try {
      const r = await apiPost("/storage/benchmark", {});
      const fmt = (n) => (n >= 1000 ? Math.round(n).toLocaleString() : n);
      if ($storageBench) {
        $storageBench.hidden = false;
        $storageBench.innerHTML = `
          <h3 class="storage-subhead">Benchmark</h3>
          <dl class="storage-stats">
            <div><dt>Write (one-by-one)</dt><dd>${fmt(r.incr_write_nodes_per_sec)} nodes/s</dd></div>
            <div><dt>Write (batched)</dt><dd>${fmt(r.batch_write_nodes_per_sec)} nodes/s</dd></div>
            <div><dt>FTS search (median)</dt><dd>${r.search_median_ms} ms</dd></div>
          </dl>
          <p class="storage-note">Write throughput measured on a throwaway in-memory
            database (${r.incr_n} nodes) - the live graph is untouched. FTS latency is
            the median of ${r.search_samples} read-only searches against this database.</p>`;
      }
      status("Benchmark complete.", "ok");
    } catch (e) {
      status(`Benchmark failed: ${e.message}`, "error");
    } finally {
      if ($storageBenchRun) {
        $storageBenchRun.disabled = false;
        $storageBenchRun.textContent = "Benchmark";
      }
    }
  }

  function openStorage() {
    if (!$storageModal) return;
    $storageModal.hidden = false;
    $storageModal.setAttribute("aria-hidden", "false");
    if ($storageBench) {
      $storageBench.hidden = true;
      $storageBench.innerHTML = "";
    }
    loadStorage();
    storageLive.open(currentDb);
    clearInterval(txTimer);
    txTimer = setInterval(loadTransactions, 3000);
  }
  function closeStorage() {
    if (!$storageModal) return;
    $storageModal.hidden = true;
    $storageModal.setAttribute("aria-hidden", "true");
    storageLive.close();
    clearInterval(txTimer);
    txTimer = null;
  }

  // ── Settings panel: embeddings config (GET/POST /config/embeddings) ──────
  // The status endpoint returns { configured, upstream, model, api_key_set } -
  // never the key. The key field is write-only: left blank on save, the stored
  // secret is kept.
  async function loadEmbeddingsConfig() {
    if (!$embStatus) return;
    setEmbMsg("");
    $embStatus.textContent = "Loading…";
    try {
      const s = await apiGet("/config/embeddings");
      if ($embUpstream) $embUpstream.value = s.upstream || "";
      if ($embModel) $embModel.value = s.model || "";
      if ($embKey) {
        $embKey.value = "";
        $embKey.placeholder = s.api_key_set
          ? "•••••• stored - leave blank to keep"
          : "not set - paste a key to enable";
      }
      $embStatus.textContent = s.configured
        ? `Configured${s.api_key_set ? " · key set" : " · no key"}`
        : "Not configured - set an upstream to enable embeddings.";
    } catch (err) {
      $embStatus.textContent = `Unavailable: ${err.message}`;
    }
  }

  function setEmbMsg(text, isError) {
    if (!$embMsg) return;
    if (!text) {
      $embMsg.hidden = true;
      $embMsg.textContent = "";
      return;
    }
    $embMsg.hidden = false;
    $embMsg.textContent = text;
    $embMsg.classList.toggle("settings-msg-error", !!isError);
  }

  async function saveEmbeddingsConfig() {
    if (!$embSave) return;
    const upstream = ($embUpstream && $embUpstream.value.trim()) || "";
    if (!upstream) {
      setEmbMsg("Upstream URL is required.", true);
      return;
    }
    const body = { upstream, model: ($embModel && $embModel.value.trim()) || "" };
    // Only send the key when the user typed one - blank keeps the stored secret.
    const key = ($embKey && $embKey.value) || "";
    if (key.trim()) body.api_key = key;

    $embSave.disabled = true;
    $embSave.textContent = "Saving…";
    setEmbMsg("");
    try {
      const r = await fetch("/config/embeddings", {
        method: "POST",
        headers: { Accept: "application/json", "Content-Type": "application/json" },
        body: JSON.stringify(body),
      });
      const data = await r.json().catch(() => ({}));
      if (!r.ok) {
        throw new Error(data.error || `${r.status} ${r.statusText}`);
      }
      // Reload first (it clears the message area), then show the confirmation
      // so it isn't wiped by the refresh.
      await loadEmbeddingsConfig();
      setEmbMsg("Saved - applied immediately, no restart needed.", false);
    } catch (err) {
      setEmbMsg(`Save failed: ${err.message}`, true);
    } finally {
      $embSave.disabled = false;
      $embSave.textContent = "Save";
    }
  }

  // ── Settings panel: text-to-Cypher provider (GET/POST /config/text2cypher) ──
  // The same contract as the embeddings section: the status never carries the
  // key; a blank key field keeps the stored secret; a save applies at once.
  async function loadText2CypherConfig() {
    if (!$t2cStatus) return;
    setT2cMsg("");
    $t2cStatus.textContent = "Loading…";
    try {
      const s = await apiGet("/config/text2cypher");
      if ($t2cUpstream) $t2cUpstream.value = s.upstream || "";
      if ($t2cModel) $t2cModel.value = s.model || "";
      if ($t2cKey) {
        $t2cKey.value = "";
        $t2cKey.placeholder = s.api_key_set
          ? "•••••• stored - leave blank to keep"
          : "not set - none needed for a local Ollama";
      }
      $t2cStatus.textContent = s.configured
        ? `Configured · ${s.model}${s.api_key_set ? " · key set" : " · no key"}`
        : "Not configured - set a chat completions URL to enable Ask.";
    } catch (err) {
      $t2cStatus.textContent = `Unavailable: ${err.message}`;
    }
  }

  function setT2cMsg(text, isError) {
    if (!$t2cMsg) return;
    if (!text) {
      $t2cMsg.hidden = true;
      $t2cMsg.textContent = "";
      return;
    }
    $t2cMsg.hidden = false;
    $t2cMsg.textContent = text;
    $t2cMsg.classList.toggle("settings-msg-error", !!isError);
  }

  async function saveText2CypherConfig() {
    if (!$t2cSave) return;
    const upstream = ($t2cUpstream && $t2cUpstream.value.trim()) || "";
    if (!upstream) {
      setT2cMsg("Chat completions URL is required.", true);
      return;
    }
    const body = { upstream, model: ($t2cModel && $t2cModel.value.trim()) || "" };
    const key = ($t2cKey && $t2cKey.value) || "";
    if (key.trim()) body.api_key = key;

    $t2cSave.disabled = true;
    $t2cSave.textContent = "Saving…";
    setT2cMsg("");
    try {
      const r = await fetch("/config/text2cypher", {
        method: "POST",
        headers: { Accept: "application/json", "Content-Type": "application/json" },
        body: JSON.stringify(body),
      });
      const data = await r.json().catch(() => ({}));
      if (!r.ok) {
        throw new Error(data.error || `${r.status} ${r.statusText}`);
      }
      await loadText2CypherConfig();
      setT2cMsg("Saved - Ask uses it from now on, no restart needed.", false);
    } catch (err) {
      setT2cMsg(`Save failed: ${err.message}`, true);
    } finally {
      $t2cSave.disabled = false;
      $t2cSave.textContent = "Save";
    }
  }

  // ── Settings panel: slow-statement log (GET/POST /config/slow-query) ──
  // Statements slower than the threshold are logged at WARN and show up in the
  // problem feed. The setting lasts until the server restarts.
  async function loadSlowQueryConfig() {
    if (!$slowStatus) return;
    setSlowMsg("");
    $slowStatus.textContent = "Loading…";
    try {
      const s = await apiGet("/config/slow-query");
      if ($slowMs) $slowMs.value = s.threshold_ms == null ? "" : String(s.threshold_ms);
      $slowStatus.textContent =
        s.threshold_ms == null
          ? `Off · ${s.slow_statements} logged since start`
          : `Logging statements over ${s.threshold_ms} ms · ${s.slow_statements} logged since start`;
    } catch (err) {
      $slowStatus.textContent = `Unavailable: ${err.message}`;
    }
  }

  function setSlowMsg(text, isError) {
    if (!$slowMsg) return;
    if (!text) {
      $slowMsg.hidden = true;
      $slowMsg.textContent = "";
      return;
    }
    $slowMsg.hidden = false;
    $slowMsg.textContent = text;
    $slowMsg.classList.toggle("settings-msg-error", !!isError);
  }

  async function saveSlowQueryConfig() {
    if (!$slowSave) return;
    const raw = ($slowMs && $slowMs.value.trim()) || "";
    const ms = raw === "" ? 0 : Number(raw);
    if (!Number.isInteger(ms) || ms < 0) {
      setSlowMsg("Enter a whole number of milliseconds, or leave it blank to turn the log off.", true);
      return;
    }
    $slowSave.disabled = true;
    $slowSave.textContent = "Saving…";
    setSlowMsg("");
    try {
      const r = await fetch("/config/slow-query", {
        method: "POST",
        headers: { Accept: "application/json", "Content-Type": "application/json" },
        body: JSON.stringify({ threshold_ms: ms === 0 ? null : ms }),
      });
      const data = await r.json().catch(() => ({}));
      if (!r.ok) {
        throw new Error(data.error || `${r.status} ${r.statusText}`);
      }
      await loadSlowQueryConfig();
      setSlowMsg(
        ms === 0 ? "Saved - the slow-statement log is off." : "Saved - applies now, until the server restarts.",
        false,
      );
    } catch (err) {
      setSlowMsg(`Save failed: ${err.message}`, true);
    } finally {
      $slowSave.disabled = false;
      $slowSave.textContent = "Save";
    }
  }

  function openSettings() {
    if (!$settingsModal) return;
    $settingsModal.hidden = false;
    $settingsModal.setAttribute("aria-hidden", "false");
    loadEmbeddingsConfig();
    loadText2CypherConfig();
    loadSlowQueryConfig();
  }
  function closeSettings() {
    if (!$settingsModal) return;
    $settingsModal.hidden = true;
    $settingsModal.setAttribute("aria-hidden", "true");
  }

  // ── Layout (task 00093) ────────────────────────────────────────────
  // fcose = "fast Compound Spring Embedder": a force-directed physics
  // layout that spreads nodes organically and animates into place.
  //
  // `randomize` controls the seed: a FRESH render (search result, Cypher
  // result, overview sample) randomises so the physics has somewhere to
  // pull from - crucial when the result has FEW OR NO edges (e.g.
  // `MATCH (n) RETURN n`), where there are no springs and only node
  // repulsion + gravity spread the nodes. An incremental expand passes
  // `randomize: false` so it nudges the existing graph instead of
  // reshuffling it. `packComponents: false` stops fcose from grid-packing
  // disconnected nodes into an overlapping clump; repulsion + gravity then
  // spread even an edgeless result. `nodeDimensionsIncludeLabels` keeps the
  // titles from colliding.
  function fcoseOptions(animate, randomize) {
    return {
      name: "fcose",
      animate: animate !== false,
      animationDuration: 500,
      randomize: randomize === true,
      fit: true,
      padding: 36,
      // Keep connected nodes close so edges don't stretch across the canvas and
      // cross each other into a hairball: shorter springs + less repulsion +
      // stronger gravity pull neighbours together (a force layout of a spread-
      // out graph is what read as "tangled edges").
      nodeRepulsion: 6000,
      idealEdgeLength: 90,
      nestingFactor: 0.1,
      gravity: 0.35,
      gravityRange: 3.2,
      packComponents: true,
      nodeSeparation: 90,
      nodeDimensionsIncludeLabels: true,
    };
  }

  // A forest (tree / hierarchy) has exactly `nodes − 1` edges per connected
  // component and no cycles. Most drevo exploration is hierarchical (search
  // trees, folder/subtree views), and a force layout tangles a tree's edges
  // needlessly - a hierarchical `breadthfirst` gives it a clean, crossing-free
  // radial layout instead. Cyclic graphs fall back to fcose.
  function isForest() {
    if (!cy) return false;
    const comps = cy.elements().components();
    if (comps.length === 0) return false;
    return comps.every((c) => c.edges().length === c.nodes().length - 1);
  }

  // `breadthfirst` (Cytoscape core - no extra vendor bundle) lays a tree out in
  // rings by hop-distance from the root: zero edge crossings, the hierarchy is
  // legible, and it still reads as the familiar radial shape.
  function breadthfirstOptions(animate) {
    return {
      name: "breadthfirst",
      animate: animate !== false,
      animationDuration: 500,
      fit: true,
      padding: 36,
      circle: true, // radial rings rather than a very wide top-down tree
      directed: false, // ring by undirected distance, robust to edge direction
      avoidOverlap: true,
      spacingFactor: 1.15,
      nodeDimensionsIncludeLabels: true,
    };
  }

  function runLayout(animate, randomize) {
    if (!cy) return;
    stopBigLayout();
    // fcose computes its whole layout in one call and blocks the tab for
    // seconds from a few hundred nodes on; a large graph goes to
    // big_layout.js, which works in slices.
    if (DrevoBigLayout.isLargeGraph(cy.nodes().length)) {
      runBigLayout(randomize === true);
      return;
    }
    // A hierarchy lays out crossing-free with breadthfirst; anything with a
    // cycle uses the (tightened) fcose force layout.
    const opts = isForest()
      ? breadthfirstOptions(animate)
      : fcoseOptions(animate, randomize);
    const layout = cy.layout(opts);
    layout.one("layoutstop", markPlaced);
    layout.run();
  }

  // ── Layout of a large graph ────────────────────────────────────────────
  // big_layout.js computes the positions one unit of work at a time. Each
  // slice below works for LAYOUT_SLICE_MS and then yields, so the tab keeps
  // painting and answering clicks; the canvas shows the picture forming and
  // a progress bar. Drawing thousands of nodes takes longer than a slice, so
  // the picture is refreshed every LAYOUT_PAINT_MS per thousand nodes.
  const LAYOUT_SLICE_MS = 12;
  const LAYOUT_PAINT_MS = 400;
  const $layoutProgress = document.getElementById("layout-progress");
  let bigLayoutRun = null;

  // Nodes a finished layout has placed keep their position when the graph
  // grows (double-click expand); the mark goes away with the element.
  function markPlaced() {
    if (cy) cy.nodes().forEach((n) => n.scratch("_drevoPlaced", true));
  }

  function showLayoutProgress(fraction) {
    if (!$layoutProgress) return;
    const percent = Math.round(fraction * 100);
    $layoutProgress.hidden = false;
    $layoutProgress.setAttribute("aria-valuenow", String(percent));
    $layoutProgress.querySelector(".layout-progress-bar").style.width = `${percent}%`;
    $layoutProgress.querySelector(".layout-progress-text").textContent =
      `Laying out ${cy.nodes().length} nodes… ${percent}%`;
  }

  function hideLayoutProgress() {
    if ($layoutProgress) $layoutProgress.hidden = true;
  }

  function stopBigLayout() {
    if (!bigLayoutRun) return;
    bigLayoutRun.cancelled = true;
    bigLayoutRun = null;
    hideLayoutProgress();
  }

  // Width of a node's title as Cytoscape draws it (11px, default font).
  let titleRuler = null;
  function titleWidth(text) {
    if (!text) return 0;
    if (!titleRuler) {
      titleRuler = document.createElement("canvas").getContext("2d");
      titleRuler.font = "11px Helvetica Neue, Helvetica, sans-serif";
    }
    // The halo around the letters is part of what must not be covered.
    return Math.ceil(titleRuler.measureText(String(text)).width) + 5;
  }

  // `fresh`: lay the whole graph out anew. Otherwise the nodes an earlier
  // layout placed stay where they are and only the new ones are fitted in.
  function runBigLayout(fresh) {
    const nodes = cy.nodes().map((n) => {
      // The size the node is drawn with once refreshEmphasis has run: it
      // follows the node's connections on the canvas.
      const size = DrevoGraphMath.nodeSize(n.degree(false));
      const node = {
        id: n.id(),
        ...DrevoBigLayout.nodeBox(size, titleWidth(n.data("title"))),
      };
      if (!fresh && n.scratch("_drevoPlaced")) {
        const at = n.position();
        node.x = at.x;
        node.y = at.y;
      }
      return node;
    });
    const edges = cy.edges().map((e) => ({ source: e.source().id(), target: e.target().id() }));
    const layout = DrevoBigLayout.createLayout(nodes, edges);
    const run = { cancelled: false };
    bigLayoutRun = run;
    showLayoutProgress(0);

    const paint = () => {
      const positions = layout.positions();
      cy.batch(() => {
        for (const p of positions) cy.getElementById(p.id).position({ x: p.x, y: p.y });
      });
      cy.fit(undefined, 28);
    };
    const paintEvery = LAYOUT_PAINT_MS * Math.max(1, nodes.length / 1000);
    let painted = performance.now();
    const slice = () => {
      if (run.cancelled) return;
      const started = performance.now();
      let done = false;
      do {
        done = layout.step(1);
      } while (!done && performance.now() - started < LAYOUT_SLICE_MS);
      if (done) {
        paint();
        markPlaced();
        hideLayoutProgress();
        bigLayoutRun = null;
        return;
      }
      showLayoutProgress(layout.progress());
      if (started - painted >= paintEvery) {
        paint();
        painted = performance.now();
      }
      // A timer, not an animation frame: a hidden tab still gets its layout.
      setTimeout(slice, 0);
    };
    setTimeout(slice, 0);
  }

  // ── Live force simulation for drag (cola) ──────────────────────────────
  // fcose gives a nice static spread; cola gives the *interactive* physics.
  // While a node is being dragged we run cola as an infinite simulation so
  // the dragged node (fixed to the cursor by cytoscape-cola) pulls its
  // connected neighbours along, exactly like the Neo4j Browser. We stop it on
  // release. `liveLayout` holds the running handle so we can stop/replace it.
  let liveLayout = null;
  // cola's spring rest-length must equal the geometry the graph is already
  // sitting in; otherwise the instant a drag starts, cola yanks edges toward a
  // different rest length and the whole graph visibly "rebuilds" instead of the
  // dragged node's neighbours smoothly trailing it.
  //
  // A single mean rest-length is NOT enough: fcose lays the graph out with
  // *variable* edge lengths (a hub like `antigram` has both long and short
  // edges), so a shared mean springs every off-mean edge toward that one value
  // and the whole graph jitters on the first drag tick even though nothing was
  // touched. The fix is a PER-EDGE rest length equal to each edge's own current
  // length: then every spring starts exactly at rest and only the dragged
  // (cursor-pinned) node perturbs its neighbourhood - the rest of the graph
  // stays put. The pure length math lives in graph_math.js so it is unit-tested
  // (graph_math.test.js). #437/#440 history: fcose's idealEdgeLength was retuned
  // to 90 while cola stayed pinned at a hardcoded 150; measuring live keeps the
  // sim in sync with whatever the static layout produced.
  function currentMeanEdgeLength() {
    if (!cy) return 90;
    const segments = cy.edges().map((e) => {
      const s = e.source().position();
      const t = e.target().position();
      return { x1: s.x, y1: s.y, x2: t.x, y2: t.y };
    });
    return DrevoGraphMath.meanEdgeLength(segments);
  }
  function colaLiveOptions() {
    // Fallback rest-length for a degenerate edge (endpoints coincident).
    const meanLen = currentMeanEdgeLength();
    return {
      name: "cola",
      infinite: true, // keep solving so the drag is live, not a one-shot
      fit: false, // re-fitting every tick while dragging is nauseating
      animate: true,
      randomize: false, // start from the current (fcose) positions
      // Per-edge rest length = that edge's CURRENT length, so every spring
      // begins exactly at rest and only the dragged neighbourhood moves - no
      // whole-graph jolt from a shared mean pulling off-mean edges.
      edgeLength: (edge) => {
        const s = edge.source().position();
        const t = edge.target().position();
        return DrevoGraphMath.segmentLength(
          { x1: s.x, y1: s.y, x2: t.x, y2: t.y },
          meanLen,
        );
      },
      nodeSpacing: 28,
      // Repacking disconnected components on start yanks every peripheral /
      // weakly-connected node across the canvas - a jolt on any graph that
      // isn't one fully-connected blob. Leave components where fcose put them.
      handleDisconnected: false,
      // Let the user keep grabbing nodes while the sim runs.
      ungrabifyWhileSimulating: false,
    };
  }
  // Run the live sim ONLY over the dragged node's closed neighbourhood (the node
  // itself + its direct neighbours + the edges between them), never the whole
  // graph. cola is a *stress* layout: over the full graph its all-pairs model
  // pulls every pair of nodes toward a distance proportional to their hop count,
  // i.e. cola's own equilibrium - which differs from the fcose layout the graph
  // is already sitting in. With `infinite: true` it keeps marching toward that
  // equilibrium for as long as the drag lasts, so distant, untouched nodes
  // visibly spread apart across the canvas (the #471 per-edge rest-length fix
  // only neutralised *adjacent* springs; the all-pairs stress term still reflows
  // everything). Restricting the layout's element set to the 1-hop neighbourhood
  // freezes every other node - cola literally can't move a node that isn't in
  // its set - so only the dragged node's direct neighbours trail it, exactly the
  // Neo4j-Browser-style local tug we want.
  function startLiveLayout(node) {
    if (!cy || !node) return;
    stopLiveLayout();
    try {
      const region = node.closedNeighborhood();
      liveLayout = region.layout(colaLiveOptions());
      liveLayout.run();
    } catch (e) {
      // cola unavailable → fall back to plain (static) dragging.
      liveLayout = null;
    }
  }
  function stopLiveLayout() {
    if (liveLayout) {
      try {
        liveLayout.stop();
      } catch (e) {
        /* ignore */
      }
      liveLayout = null;
    }
  }

  // ── Cytoscape init ─────────────────────────────────────────────────
  // Theme-aware Cytoscape stylesheet. Canvas colours (node labels, the
  // ring around each node, edge lines + captions) must match the active
  // light/dark theme, so they are parameterised here and re-applied via
  // cy.style() whenever the theme toggles.
  const CY_THEME = {
    light: {
      label: "#1b2230",
      halo: "#f6f8fb", // = canvas bg → label outline so text reads over anything
      nodeBorder: "#ffffff",
      edge: "#c4cad6",
      edgeLabel: "#687081",
      root: "#1f9d57",
      expanded: "#3f6fe6",
      selected: "#1b2230",
    },
    dark: {
      label: "#d9dde7",
      halo: "#0f1115",
      nodeBorder: "#0f1115",
      edge: "#4a4f5e",
      edgeLabel: "#c7cedd",
      root: "#76e3a4",
      expanded: "#5b8df9",
      selected: "#f5f7ff",
    },
  };
  function cyStyle(theme) {
    const t = CY_THEME[theme] || CY_THEME.dark;
    return [
      {
        selector: "node",
        style: {
          // Dynamic colour: every distinct label (or value of the property
          // picked under "Colour by") gets a stable hue.
          "background-color": (ele) => ele.data("color") || colorForKind(ele.data("kind")),
          label: "data(title)",
          color: t.label,
          "text-valign": "bottom",
          "text-margin-y": 6,
          "font-size": 11,
          // Halo + truncation so labels stay legible and don't pile into an
          // unreadable wall of text over the edges / other nodes.
          "text-outline-width": 2.5,
          "text-outline-color": t.halo,
          "text-max-width": "120px",
          "text-wrap": "ellipsis",
          // Labels only appear once the graph is zoomed in enough to read
          // them - declutters the wide-out view (like the Neo4j Browser).
          "min-zoomed-font-size": 9,
          "z-index": 10, // nodes paint above edges
          // Size grows with the node's connections on the canvas (`size` is
          // set by refreshEmphasis).
          width: (ele) => ele.data("size") || 30,
          height: (ele) => ele.data("size") || 30,
          "border-width": 1.5,
          "border-color": t.nodeBorder,
          "transition-property": "background-color, border-color, width, height",
          "transition-duration": "160ms",
        },
      },
      {
        // Hubs and the clicked node's neighbourhood keep a readable label at
        // any zoom: refreshLabelSize scales their font against the zoom.
        selector: "node.hub, node.focus",
        style: {
          "min-zoomed-font-size": 0,
          "font-size": "data(labelSize)",
          // The 120px cap scales with the font, so a label keeps its length.
          "text-max-width": "data(labelWidth)",
          "z-index": 20,
        },
      },
      {
        selector: "node.root",
        style: { "border-width": 3, "border-color": t.root },
      },
      { selector: "node.expanded", style: { "border-color": t.expanded } },
      {
        selector: "node:selected",
        style: { "border-width": 3, "border-color": t.selected },
      },
      {
        selector: "edge",
        style: {
          width: 1.2,
          "line-color": t.edge,
          "line-opacity": 0.7,
          "target-arrow-color": t.edge,
          "target-arrow-shape": "triangle",
          "arrow-scale": 0.8,
          "curve-style": "bezier",
          // Relationship-type captions are hidden by default (they were the
          // worst source of clutter) and revealed on hover / selection.
          label: "data(kind)",
          "text-opacity": 0,
          "font-size": 9,
          color: t.edgeLabel,
          "text-outline-width": 2.5,
          "text-outline-color": t.halo,
          "text-rotation": "autorotate",
          "z-index": 1,
        },
      },
      {
        // Hovered (`.hl`) or selected edge → show its caption + emphasise.
        selector: "edge.hl, edge:selected",
        style: { "text-opacity": 1, "line-opacity": 1, width: 2 },
      },
      {
        // A relationship type switched off with its chip (#858).
        selector: "edge.type-hidden",
        style: { display: "none" },
      },
    ];
  }

  // ── Light / dark theme ─────────────────────────────────────────────
  // Dark is the default; a light theme is available via the toggle.
  function currentTheme() {
    return document.documentElement.getAttribute("data-theme") || "dark";
  }
  function applyTheme(theme) {
    document.documentElement.setAttribute("data-theme", theme);
    try {
      localStorage.setItem("drevo-theme", theme);
    } catch (e) {
      /* private mode / disabled storage - non-fatal */
    }
    if ($themeToggle) $themeToggle.textContent = theme === "dark" ? "☀" : "☾";
    if (cy) cy.style(cyStyle(theme)); // re-skin the canvas to match
  }
  function initTheme() {
    let saved = "dark";
    try {
      saved = localStorage.getItem("drevo-theme") || "dark";
    } catch (e) {
      /* ignore */
    }
    applyTheme(saved);
  }

  function initCytoscape() {
    cy = cytoscape({
      container: document.getElementById("cy"),
      layout: fcoseOptions(false),
      style: cyStyle(currentTheme()),
      wheelSensitivity: 0.2,
    });

    // Single tap → inspect; double tap (same node, within the threshold)
    // → expand its 1-hop neighbourhood.
    cy.on("tap", "node", (evt) => {
      const node = evt.target;
      const id = node.id();
      const now = evt.timeStamp || Date.now();
      if (lastTapId === id && now - lastTapAt < DOUBLE_TAP_MS) {
        lastTapId = null;
        lastTapAt = 0;
        expandNode(node);
        return;
      }
      lastTapId = id;
      lastTapAt = now;
      renderInspector(node.data("raw"));
      loadFullNode(node);
      focusNeighbourhood(node);
    });
    // Tapping a relationship inspects it - the sidebar shows its type,
    // endpoints and properties, mirroring node inspection.
    cy.on("tap", "edge", (evt) => {
      renderEdgeInspector(evt.target.data("raw"));
    });
    cy.on("tap", (evt) => {
      if (evt.target === cy) {
        clearInspector();
        cy.nodes(".focus").removeClass("focus");
      }
    });
    cy.on("zoom", refreshLabelSize);

    // A right-click on a node opens the node menu; any other canvas
    // interaction closes it.
    cy.on("cxttap", "node", (evt) =>
      openNodeMenu(evt.target, evt.renderedPosition || evt.target.renderedPosition())
    );
    cy.on("tap pan zoom", closeNodeMenu);

    // Hover tooltips (task 00093): show title + kind + id near the node.
    cy.on("mouseover", "node", (evt) => showTooltip(evt.target));
    cy.on("mousemove", "node", (evt) => positionTooltip(evt.target));
    cy.on("mouseout", "node", () => hideTooltip());
    cy.on("pan zoom drag", () => hideTooltip());

    // Relationship captions are hidden by default to keep the canvas
    // readable; reveal a single edge's type on hover.
    cy.on("mouseover", "edge", (evt) => evt.target.addClass("hl"));
    cy.on("mouseout", "edge", (evt) => evt.target.removeClass("hl"));

    // Live drag physics (Neo4j-Browser-style): while a node is DRAGGED its
    // connected neighbours tug along via an infinite cola force simulation,
    // stopped on release so the graph is calm when idle.
    //
    // The simulation is armed on the first `drag` event, NOT on `grab`. `grab`
    // (mouse-down) fires on every plain click too, so arming there kicked off a
    // whole-graph re-simulation on any click - the layout visibly "rebuilt"
    // itself just from selecting a node. `drag` fires only once the pointer
    // actually moves the node, so a click now only selects/inspects and the
    // physics runs solely during a real drag. We re-emit `grab` when starting so
    // cytoscape-cola (whose own `grab` handler pins the dragged node to the
    // cursor) still pins it and the neighbours trail correctly.
    cy.on("drag", "node", (evt) => {
      const node = evt.target;
      if (liveLayout) return; // already simulating this drag
      if (node.degree(false) === 0) return; // lone node: nothing to tug
      startLiveLayout(node); // confine the sim to this node's neighbourhood
      if (liveLayout) node.emit("grab"); // let cola pin the dragged node
    });
    cy.on("free", "node", () => stopLiveLayout());
  }

  // ── Tooltips (task 00093) ──────────────────────────────────────────
  function showTooltip(node) {
    if (!$tooltip) return;
    const raw = node.data("raw") || {};
    const title = node.data("title") || DrevoGraphMath.nodeLabel(raw);
    const kind = raw.kind || node.data("kind") || "(no kind)";
    $tooltip.innerHTML = "";
    const t = document.createElement("div");
    t.className = "cy-tooltip-title";
    t.textContent = title;
    const k = document.createElement("div");
    k.className = "cy-tooltip-kind";
    k.textContent = `${kind} · id ${node.id()}`;
    $tooltip.appendChild(t);
    $tooltip.appendChild(k);
    $tooltip.setAttribute("aria-hidden", "false");
    $tooltip.classList.add("visible");
    positionTooltip(node);
  }
  function positionTooltip(node) {
    if (!$tooltip || !$tooltip.classList.contains("visible")) return;
    const p = node.renderedPosition();
    // Offset above-right of the node; the canvas is the offset parent.
    $tooltip.style.left = `${Math.round(p.x + 14)}px`;
    $tooltip.style.top = `${Math.round(p.y - 10)}px`;
  }
  function hideTooltip() {
    if (!$tooltip) return;
    $tooltip.classList.remove("visible");
    $tooltip.setAttribute("aria-hidden", "true");
  }

  // ── Double-click expansion (task 00093) ────────────────────────────
  // Fetch the clicked node's 1-hop neighbourhood and merge it into the
  // current canvas, growing the graph incrementally instead of
  // replacing it the way a results-list click does.
  async function expandNode(node) {
    const nodeId = node.data("raw") ? node.data("raw").id : Number(node.id());
    hideTooltip();
    status(`Expanding neighbours of node ${nodeId}…`);
    try {
      const sub = await apiGet(`/nodes/${nodeId}/subgraph?depth=1`);
      const added = mergeSubgraph(sub);
      node.addClass("expanded");
      // Incremental → keep current positions, just nudge the new nodes in.
      runLayout(true, false);
      cy.fit(undefined, 28);
      status(
        added === 0
          ? `Node ${nodeId} has no new neighbours.`
          : `Expanded node ${nodeId}: +${added} new element${added === 1 ? "" : "s"}.`,
        "ok"
      );
    } catch (e) {
      status(`Expand failed: ${e.message}`, "error");
    }
  }

  // ── Sign-in (#634) ─────────────────────────────────────────────────
  // When the server requires a login, the page asks GET /auth/me first and
  // shows the sign-in dialog instead of the graph. POST /auth/login sets an
  // HttpOnly session cookie that every later request carries, so nothing is
  // kept in page storage. Any request answered 401 later (an expired session)
  // brings the dialog back.
  const $signInModal = document.getElementById("sign-in-modal");
  const $signInForm = document.getElementById("sign-in-form");
  const $signInUser = document.getElementById("sign-in-user");
  const $signInPassword = document.getElementById("sign-in-password");
  const $signInMsg = document.getElementById("sign-in-msg");
  const $signInTitle = document.getElementById("sign-in-title");
  const $changeForm = document.getElementById("change-password-form");
  const $changeIntro = document.getElementById("change-password-intro");
  const $changeCurrent = document.getElementById("change-current");
  const $changeNew = document.getElementById("change-new");
  const $changeRepeat = document.getElementById("change-repeat");
  const $changeCancel = document.getElementById("change-cancel");
  const $userMenu = document.getElementById("user-menu");
  const $userName = document.getElementById("user-name");
  const $signOut = document.getElementById("sign-out");
  const $changePassword = document.getElementById("change-password");
  let signedOut = false;
  let currentUser = null;

  const nativeFetch = window.fetch.bind(window);
  window.fetch = async (input, init) => {
    const resp = await nativeFetch(input, init);
    const url = typeof input === "string" ? input : (input && input.url) || "";
    if (resp.status === 401 && !url.startsWith("/auth/") && !signedOut) showSignIn();
    return resp;
  };

  async function postJson(path, body) {
    const r = await nativeFetch(path, {
      method: "POST",
      headers: { Accept: "application/json", "Content-Type": "application/json", ...dbHeader() },
      body: JSON.stringify(body),
    });
    let json = null;
    try {
      json = await r.json();
    } catch (_) {
      // not JSON
    }
    return { status: r.status, ok: r.ok, json };
  }

  async function checkAuth() {
    try {
      const r = await nativeFetch("/auth/me", { headers: { Accept: "application/json" } });
      let body = null;
      try {
        body = await r.json();
      } catch (_) {
        // not JSON
      }
      return DrevoAuth.authView(r.status, body);
    } catch (_) {
      return DrevoAuth.authView(0, null);
    }
  }

  function setSignInMsg(text) {
    $signInMsg.textContent = text || "";
    $signInMsg.hidden = !text;
  }

  function openSignInModal() {
    $signInModal.hidden = false;
    $signInModal.setAttribute("aria-hidden", "false");
  }

  function showSignIn(message) {
    signedOut = true;
    $signInTitle.textContent = "Sign in to drevo";
    $changeForm.hidden = true;
    $signInForm.hidden = false;
    setSignInMsg(message || "");
    openSignInModal();
    $signInUser.focus();
  }

  // `forced`: the server requires the change before anything else, so the
  // dialog cannot be cancelled.
  function showChangePassword(user, forced) {
    currentUser = user;
    if (forced) signedOut = true;
    $signInTitle.textContent = "Change your password";
    $changeIntro.textContent = forced
      ? `Signed in as ${user}. Choose a new password before you continue.`
      : `Signed in as ${user}.`;
    $signInForm.hidden = true;
    $changeForm.hidden = false;
    $changeCancel.hidden = forced;
    setSignInMsg("");
    openSignInModal();
    $changeCurrent.focus();
  }

  function closeSignInModal() {
    $signInModal.hidden = true;
    $signInModal.setAttribute("aria-hidden", "true");
  }

  function showUser(user) {
    currentUser = user;
    $userMenu.hidden = !user;
    $userName.textContent = user || "";
  }

  $signInForm.addEventListener("submit", async (e) => {
    e.preventDefault();
    const username = $signInUser.value.trim();
    const password = $signInPassword.value;
    const r = await postJson("/auth/login", { username, password });
    if (!r.ok) {
      setSignInMsg(DrevoAuth.signInError(r.status, r.json));
      $signInPassword.select();
      return;
    }
    $signInPassword.value = "";
    if (r.json && r.json.passwordChangeRequired) {
      showChangePassword(r.json.user, true);
      $changeCurrent.value = password;
      $changeNew.focus();
      return;
    }
    window.location.reload();
  });

  $changeForm.addEventListener("submit", async (e) => {
    e.preventDefault();
    if ($changeNew.value !== $changeRepeat.value) {
      setSignInMsg("The new passwords do not match.");
      return;
    }
    const next = $changeNew.value;
    const r = await postJson("/cypher", DrevoAuth.changePasswordRequest($changeCurrent.value, next));
    if (!r.ok) {
      setSignInMsg((r.json && r.json.error) || `Password change failed (${r.status}).`);
      return;
    }
    // A password change ends the user's sessions: sign in again with the new
    // password.
    const again = await postJson("/auth/login", { username: currentUser, password: next });
    [$changeCurrent, $changeNew, $changeRepeat].forEach((el) => {
      el.value = "";
    });
    if (again.ok) window.location.reload();
    else showSignIn("Password changed. Sign in with the new password.");
  });

  $changeCancel.addEventListener("click", closeSignInModal);
  $changePassword.addEventListener("click", () => showChangePassword(currentUser, false));
  $signOut.addEventListener("click", async () => {
    await nativeFetch("/auth/logout", { method: "POST" });
    window.location.reload();
  });

  // ── Node menu ──────────────────────────────────────────────────────
  let menuNode = null;

  function openNodeMenu(node, at) {
    hideTooltip();
    menuNode = node;
    $nodeMenu.hidden = false;
    // Keep the menu inside the canvas.
    const box = $cyBox.getBoundingClientRect();
    const x = Math.min(at.x, box.width - $nodeMenu.offsetWidth - 4);
    const y = Math.min(at.y, box.height - $nodeMenu.offsetHeight - 4);
    $nodeMenu.style.left = `${Math.max(4, x)}px`;
    $nodeMenu.style.top = `${Math.max(4, y)}px`;
    $nodeMenu.querySelector("button").focus();
  }

  function closeNodeMenu() {
    $nodeMenu.hidden = true;
    menuNode = null;
  }

  async function copyText(text, done) {
    try {
      await navigator.clipboard.writeText(text);
      status(done, "ok");
    } catch (_) {
      status(`The clipboard is not available here; copy it by hand: ${text}`);
    }
  }

  function runNodeAction(action, node) {
    const id = node.data("raw") ? node.data("raw").id : Number(node.id());
    switch (action) {
      case "expand":
        expandNode(node);
        break;
      case "focus":
        selectResult(id, null);
        break;
      case "query":
        setEditorText(DrevoQueryHistory.neighboursQuery(id));
        $input.focus();
        status("The query is in the editor: press Ctrl/Cmd+Enter to run it.");
        break;
      case "copy-cypher":
        copyText(DrevoQueryHistory.nodeQuery(id), `Copied the Cypher for node ${id}.`);
        break;
      case "copy-id":
        copyText(String(id), `Copied node id ${id}.`);
        break;
      case "hide":
        node.remove();
        refreshEmphasis();
        renderColorLegend();
        status(`Node ${id} is hidden from the canvas (not deleted).`);
        break;
    }
  }

  $nodeMenu.addEventListener("click", (e) => {
    const item = e.target.closest("[data-action]");
    if (!item || !menuNode) return;
    const node = menuNode;
    closeNodeMenu();
    runNodeAction(item.dataset.action, node);
  });
  // The canvas has its own menu; keep the browser's out of the way.
  $cyBox.addEventListener("contextmenu", (e) => e.preventDefault());

  // ── Request progress ───────────────────────────────────────────────
  // While a query, search or Ask request runs, the status bar counts up and
  // Stop abandons the request. That only stops the browser waiting; the
  // server may still finish the work (DREVO_QUERY_TIMEOUT_MS caps queries).
  // A new request replaces a running one.
  let running = null; // {controller, timer, startedAt}

  function startRequest(label) {
    if (running) running.controller.abort();
    const req = { controller: new AbortController(), startedAt: performance.now() };
    const tick = () =>
      status(`${label}… ${DrevoQueryHistory.elapsedText(performance.now() - req.startedAt)}`);
    tick();
    req.timer = setInterval(tick, 100);
    running = req;
    $stopRequest.hidden = false;
    return req;
  }

  function finishRequest(req) {
    clearInterval(req.timer);
    if (running === req) {
      running = null;
      $stopRequest.hidden = true;
    }
  }

  // Whether `error` is this request being stopped (by Stop, not by a newer
  // request); if so, say so in the status bar.
  function reportStopped(req, error) {
    if (!error || error.name !== "AbortError") return false;
    if (running === req) {
      const after = DrevoQueryHistory.elapsedText(performance.now() - req.startedAt);
      status(
        `Stopped waiting after ${after}. The server may still finish it; ` +
          "DREVO_QUERY_TIMEOUT_MS caps how long a query may run."
      );
    }
    return true;
  }

  $stopRequest.addEventListener("click", () => {
    if (running) running.controller.abort();
  });

  // ── FTS search ──────────────────────────────────────────────────────
  async function runSearch(query) {
    const req = startRequest(`Searching for ${JSON.stringify(query)}`);
    try {
      const resp = await apiPost("/search/fts", { query, limit: 25 }, req.controller.signal);
      finishRequest(req);
      // The HTTP layer wraps the result; accept either `[ScoredNode]`
      // or `{ results: [...] }` to stay robust against minor shape
      // changes.
      const results = Array.isArray(resp) ? resp : resp.results || [];
      lastResults = results;
      renderResults(results);
      status(
        results.length === 0
          ? `No results for ${JSON.stringify(query)}.`
          : `${results.length} result${results.length === 1 ? "" : "s"}.`,
        results.length === 0 ? null : "ok"
      );
    } catch (e) {
      if (!reportStopped(req, e)) status(`Search failed: ${e.message}`, "error");
    } finally {
      finishRequest(req);
    }
  }

  // ── Cypher query mode (Neo4j-Browser-style) ────────────────────────
  // The top bar is dual-mode: an input that begins with a Cypher clause
  // keyword runs against POST /cypher (the same executor Bolt uses);
  // anything else is a full-text search. This lets `MATCH (n) RETURN n
  // LIMIT 10` Just Work the way it does in the Neo4j Browser.
  const CYPHER_RE =
    /^\s*(MATCH|OPTIONAL\s+MATCH|CREATE|MERGE|RETURN|WITH|UNWIND|CALL|DETACH\s+DELETE|DELETE|SET|REMOVE|FOREACH|SHOW\s+DATABASES|USE)\b/i;
  // A bare `USE <name>` (no trailing query) is a database switch, handled
  // client-side by moving the picker rather than a round-trip.
  const BARE_USE_RE = /^\s*USE\s+([A-Za-z0-9_-]+)\s*;?\s*$/i;
  // Admin commands whose success changes the catalog / selection - after
  // running one we refresh the database picker.
  const DB_ADMIN_RE = /^\s*(SHOW\s+DATABASES|CREATE\s+DATABASE|USE)\b/i;
  // Clauses that mutate the graph. After a successful write from this UI we
  // re-fetch the overview so the client-side sample cache cannot keep showing
  // nodes/edges the write just changed or deleted (issue #433). `CREATE
  // DATABASE` is a catalog op, not a graph write, so it is excluded here.
  const GRAPH_WRITE_RE = /\b(CREATE|MERGE|DELETE|SET|REMOVE)\b/i;
  function isGraphWrite(text) {
    return GRAPH_WRITE_RE.test(text) && !DB_ADMIN_RE.test(text);
  }
  function looksLikeCypher(text) {
    return CYPHER_RE.test(text);
  }

  async function runCypher(query) {
    const req = startRequest("Running Cypher");
    try {
      // Own fetch (not apiPost) so we can surface the executor's error
      // text - /cypher returns the parse/exec message as the body on 400.
      const r = await fetch("/cypher", {
        method: "POST",
        headers: {
          Accept: "application/json",
          "Content-Type": "application/json",
          ...dbHeader(),
        },
        body: JSON.stringify({ query }),
        signal: req.controller.signal,
      });
      const text = await r.text();
      finishRequest(req);
      if (!r.ok) {
        const message = Report.errorMessage(text);
        lastFailure = { query, params: {}, error: message, at: nowIso() };
        status(`Cypher error: ${message}`, "error");
        return false;
      }
      renderCypherResult(JSON.parse(text));
      return true;
    } catch (e) {
      if (reportStopped(req, e)) return false;
      lastFailure = { query, params: {}, error: e.message, at: nowIso() };
      status(`Cypher failed: ${e.message}`, "error");
      return false;
    } finally {
      finishRequest(req);
    }
  }

  // Neo4j-Browser-style "Connect result nodes": a query like
  // `MATCH (n) RETURN n` returns nodes but no relationships, so the canvas
  // would show a disconnected grid. Augment the result with the edges that
  // exist *between the returned nodes* (taken from the cached graph dump),
  // unioned with any relationships the query itself returned (deduped).
  function connectResultNodes(nodes, returnedEdges) {
    const byId = new Map();
    for (const e of returnedEdges || []) byId.set(e.id, e);
    if (nodes.length > 1 && graphCache) {
      const idSet = new Set(nodes.map((n) => n.id));
      for (const e of inducedEdges(idSet)) {
        if (!byId.has(e.id)) byId.set(e.id, e);
      }
    }
    return [...byId.values()];
  }

  function renderCypherResult(resp) {
    const graph = resp.graph || { nodes: [], edges: [] };
    const edges = connectResultNodes(graph.nodes, graph.edges);
    // Show the view first: the graph is laid out in a visible canvas.
    showView(DrevoResultsView.defaultView(resp));
    // Draw whatever nodes/relationships the query touched, plus the edges
    // that connect the returned nodes to each other.
    if (graph.nodes.length > 0) {
      renderSubgraph({ nodes: graph.nodes, edges }, null);
    } else if (cy) {
      cy.elements().remove();
    }
    renderCypherRows(resp.columns || [], resp.rows || []);
    renderCypherJson(resp);
    renderResultSummary((resp.rows || []).length);
    // Re-apply the view now that the table exists (it decides Copy CSV).
    showView(currentView);
    const s = resp.stats || {};
    const writes =
      (s.nodes_created || 0) +
      (s.relationships_created || 0) +
      (s.properties_set || 0) +
      (s.nodes_deleted || 0) +
      (s.relationships_deleted || 0);
    const writeNote = writes > 0 ? ` · ${writes} write${writes === 1 ? "" : "s"}` : "";
    status(
      `${resp.rows.length} row${resp.rows.length === 1 ? "" : "s"} · graph: ${
        graph.nodes.length
      } node${graph.nodes.length === 1 ? "" : "s"}, ${edges.length} edge${
        edges.length === 1 ? "" : "s"
      }${writeNote}.`,
      "ok"
    );
  }

  // ── Result views: Graph / Table / JSON ─────────────────────────────
  // The main area shows the last result in one of three views. The graph view
  // is the Cytoscape canvas; Cytoscape cannot measure a hidden container, so
  // it is resized and refitted whenever the graph view comes back. Only user
  // actions switch the view: the overview that loads on start redraws the
  // canvas but leaves a table the user is reading on screen.
  let currentView = "graph";
  let lastTable = null; // {columns, rows} of the last Cypher result

  function showView(view) {
    currentView = view;
    for (const tab of $viewTabs.querySelectorAll("[data-view]")) {
      tab.setAttribute("aria-selected", String(tab.dataset.view === view));
    }
    $cyBox.hidden = view !== "graph";
    $tableView.hidden = view !== "table";
    $jsonView.hidden = view !== "json";
    $copyCsv.hidden = !(view === "table" && lastTable && lastTable.rows.length > 0);
    if (view === "graph" && cy) {
      cy.resize();
      if (cy.elements().length > 0) cy.fit(undefined, 28);
    }
  }

  // Render a Cypher result's rows in the Table view. Node cells stay
  // clickable and load the node's 2-hop neighbourhood in the Graph view.
  function renderCypherRows(columns, rows) {
    lastTable = { columns, rows };
    $tableView.innerHTML = "";
    $viewMeta.textContent = `${rows.length} row${rows.length === 1 ? "" : "s"}`;
    if (rows.length === 0) {
      const p = document.createElement("p");
      p.className = "view-empty";
      p.textContent = "Query returned no rows.";
      $tableView.appendChild(p);
      return;
    }
    const table = document.createElement("table");
    table.className = "cypher-table";
    const thead = document.createElement("thead");
    const htr = document.createElement("tr");
    for (const c of columns) {
      const th = document.createElement("th");
      th.textContent = c;
      htr.appendChild(th);
    }
    thead.appendChild(htr);
    table.appendChild(thead);
    const tbody = document.createElement("tbody");
    for (const row of rows) {
      const tr = document.createElement("tr");
      for (const cell of row) {
        const td = document.createElement("td");
        const v = DrevoResultsView.cellValue(cell);
        td.className = `cell-${v.kind}`;
        td.textContent = v.text;
        if (v.kind === "node") {
          td.title = `Show the neighbourhood of node ${v.id}`;
          td.addEventListener("click", () => selectResult(v.id, null));
        }
        tr.appendChild(td);
      }
      tbody.appendChild(tr);
    }
    table.appendChild(tbody);
    $tableView.appendChild(table);
  }

  // The JSON view shows what the query returned: columns, rows and stats.
  function renderCypherJson(resp) {
    const { columns, rows, stats } = resp;
    $jsonView.textContent = JSON.stringify({ columns, rows, stats }, null, 2);
  }

  // The left rail keeps full-text search results; for a Cypher result it
  // shows one line pointing at the Table view.
  function renderResultSummary(rowCount) {
    $results.innerHTML = "";
    const li = document.createElement("li");
    li.className = "results-summary";
    li.textContent = `Cypher result: ${rowCount} row${rowCount === 1 ? "" : "s"} - open the Table view`;
    li.addEventListener("click", () => showView("table"));
    $results.appendChild(li);
  }

  // Copy the table as CSV. When the browser refuses clipboard access (no
  // permission, or the page is not focused), the CSV is downloaded instead.
  async function copyCsv() {
    if (!lastTable) return;
    const csv = DrevoResultsView.toCsv(lastTable.columns, lastTable.rows);
    const rows = `${lastTable.rows.length} row${lastTable.rows.length === 1 ? "" : "s"}`;
    try {
      await navigator.clipboard.writeText(csv);
      status(`Copied ${rows} as CSV.`, "ok");
    } catch (_) {
      const a = document.createElement("a");
      a.href = URL.createObjectURL(new Blob([csv], { type: "text/csv;charset=utf-8" }));
      a.download = "drevo-result.csv";
      a.click();
      setTimeout(() => URL.revokeObjectURL(a.href), 0);
      status(`The clipboard is not available here; downloaded ${rows} as drevo-result.csv.`, "ok");
    }
  }

  function renderResults(results) {
    $results.innerHTML = "";
    if (results.length === 0) {
      const li = document.createElement("li");
      li.className = "results-empty";
      li.textContent = "No matching nodes.";
      $results.appendChild(li);
      return;
    }
    for (const r of results) {
      const node = r.node || r;
      const li = document.createElement("li");
      li.dataset.nodeId = String(node.id);
      const title = document.createElement("span");
      title.className = "result-title";
      title.textContent = DrevoGraphMath.nodeLabel(node);
      li.appendChild(title);
      const meta = document.createElement("span");
      meta.className = "result-meta";
      meta.textContent = `${node.kind || "(no kind)"} · id ${node.id}`;
      li.appendChild(meta);
      li.addEventListener("click", () => selectResult(node.id, li));
      $results.appendChild(li);
    }
  }

  async function selectResult(nodeId, liEl) {
    // Mark selection in the results list.
    Array.from($results.querySelectorAll("li.selected")).forEach((el) =>
      el.classList.remove("selected")
    );
    if (liEl) liEl.classList.add("selected");
    currentRootId = nodeId;
    status(`Loading 2-hop subgraph around node ${nodeId}…`);
    try {
      // /subgraph endpoint already returns { nodes, edges }.
      const sub = await apiGet(`/nodes/${nodeId}/subgraph?depth=2`);
      showView("graph");
      renderSubgraph(sub, nodeId);
      status(
        `Loaded ${sub.nodes.length} node${
          sub.nodes.length === 1 ? "" : "s"
        }, ${sub.edges.length} edge${sub.edges.length === 1 ? "" : "s"}.`,
        "ok"
      );
      // Also pre-fill the inspector with the root node.
      const root = sub.nodes.find((n) => n.id === nodeId);
      if (root) renderInspector(root);
    } catch (e) {
      status(`Subgraph load failed: ${e.message}`, "error");
    }
  }

  // ── Cytoscape rendering ────────────────────────────────────────────
  // Map a wire subgraph to Cytoscape element descriptors.
  function toElements(subgraph, rootId) {
    const nodes = (subgraph.nodes || []).map((n) => ({
      group: "nodes",
      data: {
        id: String(n.id),
        title: DrevoGraphMath.nodeLabel(n),
        kind: n.kind || "",
        color: nodeColor(n),
        raw: n,
      },
      classes: n.id === rootId ? "root" : "",
    }));
    const edges = (subgraph.edges || []).map((e) => ({
      group: "edges",
      data: {
        id: `e${e.id}`,
        source: String(e.from_id),
        target: String(e.to_id),
        kind: e.kind || "",
        raw: e,
      },
    }));
    return { nodes, edges };
  }

  // Replace the canvas with a fresh subgraph (results-list click).
  function renderSubgraph(subgraph, rootId) {
    if (!cy) return;
    overviewShown = false;
    stopLiveLayout(); // don't leave a cola sim running on removed elements
    stopBigLayout(); // nor a layout placing them
    cy.elements().remove();
    const { nodes, edges } = toElements(subgraph, rootId);
    cy.add(nodes);
    cy.add(edges);
    // Fresh render → randomise the seed so even an edgeless result spreads.
    runLayout(true, true);
    cy.fit(undefined, 28);
    refreshEmphasis();
    renderColorLegend();
    renderTypeChips();
  }

  // ── Emphasis: node size, hubs, focus ───────────────────────────────
  // Every node's size follows its connections on the canvas, and the most
  // connected ones (hubs) keep a readable label at any zoom.
  function refreshEmphasis() {
    if (!cy) return;
    const degrees = new Map();
    cy.nodes().forEach((n) => degrees.set(Number(n.id()), n.degree(false)));
    const hubs = DrevoGraphMath.hubIds(degrees, { max: 8 });
    cy.batch(() => {
      cy.nodes().forEach((n) => {
        n.data("size", DrevoGraphMath.nodeSize(degrees.get(Number(n.id())) || 0));
        n.toggleClass("hub", hubs.has(Number(n.id())));
      });
    });
    refreshLabelSize();
  }

  // Keep emphasised labels about 11px on screen whatever the zoom.
  function refreshLabelSize() {
    if (!cy) return;
    const size = DrevoGraphMath.labelFontSize(cy.zoom());
    const width = `${Math.round((120 * size) / 11)}px`;
    cy.batch(() =>
      cy.nodes(".hub, .focus").forEach((n) => n.data({ labelSize: size, labelWidth: width }))
    );
  }

  // Label the clicked node and its most connected neighbours (up to 8, so a
  // dense cluster stays readable) until the background is clicked.
  function focusNeighbourhood(node) {
    const degrees = new Map();
    node.neighborhood("node").forEach((n) => degrees.set(Number(n.id()), n.degree(false)));
    const shown = DrevoGraphMath.hubIds(degrees, { max: 8, minDegree: 0 });
    cy.batch(() => {
      cy.nodes(".focus").removeClass("focus");
      node.addClass("focus");
      node.neighborhood("node").forEach((n) => {
        if (shown.has(Number(n.id()))) n.addClass("focus");
      });
    });
    refreshLabelSize();
  }

  // Merge a subgraph into the existing canvas (double-click expand),
  // skipping elements already present. Returns the count added.
  function mergeSubgraph(subgraph) {
    if (!cy) return 0;
    const { nodes, edges } = toElements(subgraph, currentRootId);
    let added = 0;
    for (const el of [...nodes, ...edges]) {
      if (cy.getElementById(el.data.id).empty()) {
        cy.add(el);
        added++;
      }
    }
    if (added > 0) {
      refreshEmphasis();
      renderColorLegend();
      renderTypeChips();
    }
    return added;
  }

  // ── Relationship-type chips (#858) ─────────────────────────────────
  // One chip per relationship type on the canvas, most common first; a
  // click hides the edges of that type, or shows them again. Only what is
  // drawn changes: the nodes stay where they are.
  function renderTypeChips() {
    if (!$typeChips || !cy) return;
    const types = DrevoGraphMath.relationshipTypes(
      cy.edges().map((e) => ({ kind: e.data("kind") }))
    );
    $typeChips.innerHTML = "";
    for (const [type, count] of types) {
      const chip = document.createElement("button");
      chip.type = "button";
      chip.className = "kind-chip";
      const off = hiddenTypes.has(type);
      chip.classList.toggle("off", off);
      chip.setAttribute("aria-pressed", off ? "false" : "true");
      chip.title = off ? `Show the ${type} relationships` : `Hide the ${type} relationships`;
      const name = document.createElement("span");
      name.className = "kind-chip-name";
      name.textContent = type;
      const c = document.createElement("span");
      c.className = "kind-chip-count";
      c.textContent = String(count);
      chip.appendChild(name);
      chip.appendChild(c);
      chip.addEventListener("click", () => {
        hiddenTypes = DrevoGraphMath.toggleType(hiddenTypes, type);
        renderTypeChips();
      });
      $typeChips.appendChild(chip);
    }
    if (types.length === 0) {
      const none = document.createElement("span");
      none.className = "kind-chips-empty";
      none.textContent = "none";
      $typeChips.appendChild(none);
    }
    cy.batch(() =>
      cy.edges().forEach((e) => {
        e.toggleClass("type-hidden", hiddenTypes.has(e.data("kind") || "(no kind)"));
      })
    );
  }

  // ── Inspector ──────────────────────────────────────────────────────
  // The node the inspector shows, so a late answer for another one is not
  // drawn over it.
  let inspectedNodeId = null;

  // A node of the overview comes without its body and its large properties.
  // Fetch the whole node when it is opened and show it if it is still the
  // one in the inspector.
  async function loadFullNode(node) {
    const raw = node.data("raw");
    if (!raw || raw.body !== undefined) return;
    try {
      const full = await apiGet(`/nodes/${raw.id}`);
      node.data("raw", full);
      if (inspectedNodeId === raw.id) renderInspector(full);
    } catch (_) {
      // The node may be gone, or the server away: what the overview had
      // stays in the inspector.
    }
  }

  // Properties the overview left out because they are large.
  function addOmittedRow(item) {
    if (Array.isArray(item.omitted) && item.omitted.length > 0) {
      addRow("not shown", item.omitted.join(", "), "Large values are left out of the overview");
    }
  }

  function renderInspector(node) {
    if (!node) return clearInspector();
    inspectedNodeId = node.id;
    $inspectorBody.innerHTML = "";
    const kindBadge = document.createElement("div");
    kindBadge.className = "inspector-kind";
    kindBadge.textContent = node.kind || "(no kind)";
    $inspectorBody.appendChild(kindBadge);
    const heading = document.createElement("h3");
    heading.textContent = DrevoGraphMath.nodeLabel(node);
    heading.style.margin = "0.25rem 0 0.6rem";
    $inspectorBody.appendChild(heading);
    addRow("id", String(node.id));
    if (node.uuid) addRow("uuid", uuidToHyphenated(node.uuid));
    if (node.created_at !== undefined) addValueRow("created_at", node.created_at);
    if (node.updated_at !== undefined) addValueRow("updated_at", node.updated_at);
    const props = node.properties || {};
    for (const k of Object.keys(props).sort()) {
      addValueRow(k, props[k]);
    }
    addOmittedRow(node);
  }
  // Inspect a relationship. Edges carry a different wire shape than
  // nodes ({id, kind, from_id, to_id, weight, created_at, properties}),
  // so they get their own renderer instead of squeezing through
  // `renderInspector` (which assumes node fields like `title`).
  function renderEdgeInspector(edge) {
    if (!edge) return clearInspector();
    inspectedNodeId = null;
    $inspectorBody.innerHTML = "";
    const kindBadge = document.createElement("div");
    kindBadge.className = "inspector-kind";
    kindBadge.textContent = edge.kind || "(no kind)";
    $inspectorBody.appendChild(kindBadge);
    const heading = document.createElement("h3");
    // Prefer the endpoints' titles (if their nodes are on the canvas)
    // so the header reads as a relationship, not two bare ids.
    heading.textContent = `${endpointLabel(edge.from_id)} → ${endpointLabel(
      edge.to_id
    )}`;
    heading.style.margin = "0.25rem 0 0.6rem";
    $inspectorBody.appendChild(heading);
    addRow("id", String(edge.id));
    if (edge.uuid) addRow("uuid", uuidToHyphenated(edge.uuid));
    addNodeLinkRow("from", edge.from_id);
    addNodeLinkRow("to", edge.to_id);
    if (edge.weight !== undefined) addRow("weight", String(edge.weight));
    if (edge.created_at !== undefined) addValueRow("created_at", edge.created_at);
    const props = edge.properties || {};
    for (const k of Object.keys(props).sort()) {
      addValueRow(k, props[k]);
    }
    addOmittedRow(edge);
  }
  // Human label for an endpoint id - the node's label if it is currently
  // on the canvas, otherwise `#<id>`.
  function endpointLabel(id) {
    if (cy) {
      const el = cy.getElementById(String(id));
      if (!el.empty()) {
        const raw = el.data("raw");
        if (raw) return DrevoGraphMath.nodeLabel(raw);
      }
    }
    return `#${id}`;
  }
  // Append a `key: value` row and return the value element.
  function addRow(k, v, title) {
    const row = document.createElement("div");
    row.className = "inspector-row";
    const kEl = document.createElement("span");
    kEl.className = "k";
    kEl.textContent = k;
    const vEl = document.createElement("span");
    vEl.className = "v";
    vEl.textContent = v;
    // Raw value tooltip (e.g. the original epoch millis behind a humanised
    // timestamp) so nothing is lost to formatting.
    if (title) vEl.title = title;
    row.appendChild(kEl);
    row.appendChild(vEl);
    $inspectorBody.appendChild(row);
    return vEl;
  }

  // A row for a stored value: dates as UTC text with the raw value in the
  // tooltip, strings without quotes, null dimmed, lists and maps as JSON, and
  // text past CLIP_CHARS clipped behind Show more / Show less.
  const CLIP_CHARS = 300;
  function addValueRow(key, value) {
    const v = DrevoResultsView.propertyValue(key, value);
    const vEl = addRow(key, "", v.title);
    vEl.classList.add(`val-${v.kind}`);
    const text = document.createElement("span");
    vEl.appendChild(text);
    const clip = DrevoResultsView.clipText(v.text, CLIP_CHARS);
    text.textContent = clip.text;
    if (!clip.clipped) return;
    const more = document.createElement("button");
    more.type = "button";
    more.className = "inspector-more";
    more.textContent = "Show more";
    more.addEventListener("click", () => {
      const open = more.textContent === "Show more";
      text.textContent = open ? v.text : clip.text;
      more.textContent = open ? "Show less" : "Show more";
    });
    vEl.appendChild(more);
  }

  // A row linking to a node by id (a relationship's end): its label, and a
  // click opens its neighbourhood in the Graph view.
  function addNodeLinkRow(key, id) {
    const vEl = addRow(key, "");
    const link = document.createElement("button");
    link.type = "button";
    link.className = "inspector-link";
    const label = endpointLabel(id);
    link.textContent = label === `#${id}` ? label : `${label} (#${id})`;
    link.title = `Show the neighbourhood of node ${id}`;
    link.addEventListener("click", () => selectResult(id, null));
    vEl.appendChild(link);
  }
  function clearInspector() {
    inspectedNodeId = null;
    $inspectorBody.innerHTML =
      '<p class="inspector-empty">Click a node in the canvas to view its properties.</p>';
  }

  // ── UUID byte-array → hyphenated string ────────────────────────────
  function uuidToHyphenated(bytes) {
    if (typeof bytes === "string") return bytes;
    if (!Array.isArray(bytes) || bytes.length !== 16) return JSON.stringify(bytes);
    const hex = bytes.map((b) => b.toString(16).padStart(2, "0")).join("");
    return (
      hex.slice(0, 8) +
      "-" +
      hex.slice(8, 12) +
      "-" +
      hex.slice(12, 16) +
      "-" +
      hex.slice(16, 20) +
      "-" +
      hex.slice(20)
    );
  }

  // ── Graph overview (Neo4j-Browser-style initial view) ──────────────
  // On load drevo shows a bounded sample of the graph instead of a blank
  // canvas. The sample size is user-configurable (#node-limit, mirroring
  // Neo4j's "Initial Node Display Limit"), and per-kind chips let you
  // focus one label at a time. Dumping all ~thousands of nodes at once
  // would be an unreadable hairball, so we cap the display like Neo4j.

  /** Read the configurable sample size, clamped to a sane range. */
  function currentLimit() {
    if (!$nodeLimit) return 50;
    const limit = DrevoGraphMath.clampNodeLimit($nodeLimit.value);
    // Show the value in use: a number above the maximum, or not a number,
    // must not stay in the field as if it had been applied.
    $nodeLimit.value = String(limit);
    return limit;
  }

  /** Fetch the graph once, build the degree map, draw the first sample. */
  async function loadOverview() {
    markStale(false);
    status("Loading graph overview…");
    try {
      const dump = await apiGet("/export/overview");
      graphCache = { nodes: dump.nodes || [], edges: dump.edges || [] };
      degreeById.clear();
      for (const e of graphCache.edges) {
        degreeById.set(e.from_id, (degreeById.get(e.from_id) || 0) + 1);
        degreeById.set(e.to_id, (degreeById.get(e.to_id) || 0) + 1);
      }
      renderKindChips();
      renderColorByOptions();
      renderSample();
    } catch (e) {
      status(`Overview load failed: ${e.message}`, "error");
    }
  }

  /** Distinct kinds with counts, most-common first. */
  function kindCounts() {
    const counts = new Map();
    for (const n of (graphCache && graphCache.nodes) || []) {
      const k = n.kind || "(no kind)";
      counts.set(k, (counts.get(k) || 0) + 1);
    }
    return [...counts.entries()].sort((a, b) => b[1] - a[1] || a[0].localeCompare(b[0]));
  }

  /** Build the clickable label-chip rail (an "All" chip + one per kind). */
  function renderKindChips() {
    if (!$kindChips) return;
    $kindChips.innerHTML = "";
    const total = (graphCache && graphCache.nodes.length) || 0;
    const makeChip = (label, count, kindOrNull) => {
      const chip = document.createElement("button");
      chip.type = "button";
      chip.className = "kind-chip";
      if (activeKind === kindOrNull) chip.classList.add("active");
      if (kindOrNull) chip.style.setProperty("--chip-color", colorForKind(kindOrNull));
      const name = document.createElement("span");
      name.className = "kind-chip-name";
      name.textContent = label;
      const c = document.createElement("span");
      c.className = "kind-chip-count";
      c.textContent = String(count);
      chip.appendChild(name);
      chip.appendChild(c);
      chip.addEventListener("click", () => {
        activeKind = kindOrNull;
        renderKindChips();
        showView("graph");
        renderSample();
      });
      return chip;
    };
    $kindChips.appendChild(makeChip("All", total, null));
    const counts = kindCounts();
    const filter = $kindFilter.value;
    const { shown, hidden } = DrevoGraphMath.visibleKinds(counts, {
      filter,
      expanded: kindsExpanded,
      active: activeKind,
    });
    for (const [kind, count] of shown) {
      $kindChips.appendChild(makeChip(kind, count, kind));
    }
    if (filter.trim() && shown.length === 0) {
      const none = document.createElement("span");
      none.className = "kind-chips-empty";
      none.textContent = "No label matches.";
      $kindChips.appendChild(none);
    }
    // "Show all" when labels are hidden; "Show fewer" once expanded.
    const collapsible =
      kindsExpanded &&
      !filter.trim() &&
      DrevoGraphMath.visibleKinds(counts, { active: activeKind }).hidden > 0;
    $kindMore.hidden = !(hidden > 0 || collapsible);
    $kindMore.textContent = hidden > 0 ? `Show all ${counts.length} labels` : "Show fewer";
  }

  /** Pick the top-`limit` highest-degree nodes from a pool (id asc ties). */
  function pickSampleNodes(pool, limit) {
    return [...pool]
      .sort(
        (a, b) =>
          (degreeById.get(b.id) || 0) - (degreeById.get(a.id) || 0) || a.id - b.id
      )
      .slice(0, limit);
  }

  /** Edges whose BOTH endpoints are in the sampled set (no dangling ends). */
  function inducedEdges(idSet) {
    return ((graphCache && graphCache.edges) || []).filter(
      (e) => idSet.has(e.from_id) && idSet.has(e.to_id)
    );
  }

  /** Render the current view: a bounded, induced sample of the cache. */
  function renderSample() {
    if (!graphCache) return;
    const limit = currentLimit();
    const pool = activeKind
      ? graphCache.nodes.filter((n) => (n.kind || "(no kind)") === activeKind)
      : graphCache.nodes;
    const sample = pickSampleNodes(pool, limit);
    const idSet = new Set(sample.map((n) => n.id));
    const edges = inducedEdges(idSet);
    renderSubgraph({ nodes: sample, edges }, null);
    overviewShown = true;
    const scope = activeKind ? `kind “${activeKind}”` : "all kinds";
    status(
      `Overview: ${sample.length} of ${pool.length} node${
        pool.length === 1 ? "" : "s"
      } (${scope}), ${edges.length} edge${edges.length === 1 ? "" : "s"}.`,
      "ok"
    );
  }

  // ── Database picker (multi-database catalog) ───────────────────────
  // Fetch the catalog and (re)populate the dropdown, keeping the current
  // selection if it still exists (otherwise falling back to `default`).
  async function loadDatabases() {
    if (!$dbSelect) return;
    try {
      const info = await apiGet("/databases");
      databasesInfo = info;
      const names = info.databases || ["drevo"];
      if (!names.includes(currentDb)) currentDb = info.default || "drevo";
      $dbSelect.innerHTML = "";
      for (const name of names) {
        const opt = document.createElement("option");
        opt.value = name;
        opt.textContent = DbAccess ? DbAccess.optionLabel(info, name) : name;
        if (name === currentDb) opt.selected = true;
        $dbSelect.appendChild(opt);
      }
      showAccess();
    } catch (e) {
      status(`Could not load databases: ${e.message}`, "error");
    }
  }

  // Mark the active database read-only, and turn off what would write: the
  // read-only badge next to the picker, the New database button on a
  // read-only server, and Shrink.
  function showAccess() {
    if (!DbAccess) return;
    const reason = DbAccess.writeBlockedReason(databasesInfo, currentDb);
    if ($dbAccess) {
      $dbAccess.hidden = reason === null;
      if (reason) $dbAccess.title = `${reason} Reads, search and export work.`;
    }
    if ($dbNew) {
      const canCreate = DbAccess.canCreateDatabases(databasesInfo);
      $dbNew.disabled = !canCreate;
      $dbNew.title = canCreate ? "Create a new database" : "The server is read-only.";
    }
    if ($storageShrink) {
      $storageShrink.disabled = reason !== null;
      $storageShrink.title =
        reason || "Rebuild the database file in place to reclaim bloat (online, no restart)";
    }
  }

  // Switch the active database and reload the overview from it. Clears the
  // canvas/cache first so stale nodes from the previous database never
  // linger.
  async function switchDatabase(name) {
    if (!name || name === currentDb) return;
    currentDb = name;
    // The picker follows a switch it did not make (a database just created).
    if ($dbSelect && $dbSelect.value !== name) $dbSelect.value = name;
    showAccess();
    graphCache = null;
    activeKind = null;
    hiddenTypes = new Set();
    if (liveSource) openLiveStream();
    status(`Switched to database “${name}”.`, "ok");
    showView("graph");
    await loadOverview();
  }

  // The New database dialog: a name, where the values go and, on disk,
  // where the relationships go. Creates the database, then switches to it.
  const $newDbModal = document.getElementById("newdb-modal");
  const $newDbForm = document.getElementById("newdb-form");
  const $newDbName = document.getElementById("newdb-name");
  const $newDbStorage = document.getElementById("newdb-storage");
  const $newDbRelationships = document.getElementById("newdb-relationships");
  const $newDbMsg = document.getElementById("newdb-msg");
  const $newDbClose = document.getElementById("newdb-close");

  // Relationships are a choice for a database on disk only.
  function syncNewDbRelationships() {
    if (!$newDbStorage || !$newDbRelationships) return;
    const onDisk = $newDbStorage.value === "disk";
    $newDbRelationships.disabled = !onDisk;
    if (!onDisk) $newDbRelationships.value = "";
  }

  function createDatabase() {
    if (!$newDbModal) return;
    $newDbForm.reset();
    syncNewDbRelationships();
    $newDbMsg.hidden = true;
    $newDbModal.hidden = false;
    $newDbModal.setAttribute("aria-hidden", "false");
    $newDbName.focus();
  }

  function closeNewDatabase() {
    if (!$newDbModal) return;
    $newDbModal.hidden = true;
    $newDbModal.setAttribute("aria-hidden", "true");
  }

  async function submitNewDatabase(e) {
    e.preventDefault();
    const body = DbAccess.createRequest(
      $newDbName.value,
      $newDbStorage.value,
      $newDbRelationships.value,
    );
    if (!body) return;
    try {
      await apiPost("/databases", body);
      closeNewDatabase();
      await loadDatabases();
      await switchDatabase(body.name);
    } catch (err) {
      $newDbMsg.textContent = `Create database failed: ${err.message}`;
      $newDbMsg.hidden = false;
    }
  }

  if ($newDbModal) {
    $newDbStorage.addEventListener("change", syncNewDbRelationships);
    $newDbForm.addEventListener("submit", submitNewDatabase);
    $newDbClose.addEventListener("click", closeNewDatabase);
    $newDbModal.addEventListener("click", (e) => {
      if (e.target === $newDbModal) closeNewDatabase();
    });
  }

  if ($dbSelect) {
    $dbSelect.addEventListener("change", () => switchDatabase($dbSelect.value));
  }
  if ($dbNew) {
    $dbNew.addEventListener("click", () => createDatabase());
  }

  // ── Query editor: run keys and history ─────────────────────────────
  // The query bar is a textarea that grows with its text. The history (newest
  // first, at most 50) is kept per browser in localStorage; storage can be
  // unavailable (private mode, blocked site data), so it is best-effort.
  const HISTORY_KEY = "drevo.queryHistory";
  let queryHistory = loadHistory();
  let historyIndex = -1; // -1 = the text being typed, 0 = newest entry
  let historyDraft = ""; // the typed text, kept while stepping through history

  function loadHistory() {
    try {
      return DrevoQueryHistory.parseHistory(localStorage.getItem(HISTORY_KEY));
    } catch (_) {
      return [];
    }
  }

  function rememberQuery(q) {
    queryHistory = DrevoQueryHistory.pushQuery(queryHistory, q);
    historyIndex = -1;
    try {
      localStorage.setItem(HISTORY_KEY, JSON.stringify(queryHistory));
    } catch (_) {
      // Not persisted; the history still works for this page.
    }
  }

  // Fit the editor's height to its text (CSS caps it and then it scrolls).
  function autosizeEditor() {
    $input.style.height = "auto";
    $input.style.height = `${$input.scrollHeight + 2}px`;
  }

  function setEditorText(text) {
    $input.value = text;
    autosizeEditor();
    $input.setSelectionRange(text.length, text.length);
  }

  function renderHistoryMenu() {
    $historyMenu.innerHTML = "";
    if (queryHistory.length === 0) {
      const li = document.createElement("li");
      li.className = "history-empty";
      li.textContent = "No queries yet.";
      $historyMenu.appendChild(li);
      return;
    }
    for (const q of queryHistory) {
      const li = document.createElement("li");
      li.setAttribute("role", "option");
      li.textContent = q;
      li.title = q;
      li.addEventListener("click", () => {
        setEditorText(q);
        closeHistoryMenu();
        $input.focus();
      });
      $historyMenu.appendChild(li);
    }
  }

  function openHistoryMenu() {
    renderHistoryMenu();
    $historyMenu.hidden = false;
    $historyToggle.setAttribute("aria-expanded", "true");
  }

  function closeHistoryMenu() {
    $historyMenu.hidden = true;
    $historyToggle.setAttribute("aria-expanded", "false");
  }

  $input.addEventListener("keydown", (e) => {
    if (DrevoQueryHistory.isRunKey(e, $input.value)) {
      e.preventDefault();
      closeHistoryMenu();
      $form.requestSubmit();
      return;
    }
    if (e.altKey && (e.key === "ArrowUp" || e.key === "ArrowDown")) {
      e.preventDefault();
      if (historyIndex === -1) historyDraft = $input.value;
      const step = DrevoQueryHistory.stepHistory(
        queryHistory,
        historyIndex,
        e.key === "ArrowUp" ? "back" : "forward"
      );
      historyIndex = step.index;
      setEditorText(step.text === null ? historyDraft : step.text);
    }
  });
  // Editing a recalled query makes it the new draft.
  $input.addEventListener("input", () => {
    historyIndex = -1;
    autosizeEditor();
  });
  $historyToggle.addEventListener("click", () => {
    if ($historyMenu.hidden) openHistoryMenu();
    else closeHistoryMenu();
  });
  document.addEventListener("click", (e) => {
    if (!$historyMenu.hidden && !$form.contains(e.target)) closeHistoryMenu();
  });

  // ── Ask: plain language → Cypher ───────────────────────────────────
  // `drevo.cypher.fromText` turns the editor's text into Cypher with the LLM
  // the server is configured with (`DREVO_TEXT2CYPHER_*`). The generated query
  // replaces the text for review and is never run automatically: it may write.
  let text2cypher = null; // {model} from GET /, or null when not configured
  const ASK_SETUP =
    "Ask needs text-to-Cypher on the server: set DREVO_TEXT2CYPHER_UPSTREAM " +
    "(an OpenAI-compatible chat/completions URL, e.g. a local Ollama) and " +
    "DREVO_TEXT2CYPHER_MODEL, then restart drevo.";

  function setAskAvailability(config) {
    text2cypher = config;
    $askButton.setAttribute("aria-disabled", String(!config));
    $askButton.title = config
      ? `Ask in plain language: ${config.model || "the configured model"} turns the text into Cypher for you to review`
      : ASK_SETUP;
  }

  async function askQuestion() {
    if ($askButton.getAttribute("aria-busy") === "true") return;
    if (!text2cypher) {
      status(ASK_SETUP);
      return;
    }
    const question = $input.value.trim();
    if (!question) {
      status("Type a question first, e.g. “which tasks are completed?”, then press Ask.");
      $input.focus();
      return;
    }
    closeHistoryMenu();
    rememberQuery(question);
    $askButton.setAttribute("aria-busy", "true");
    $askButton.textContent = "Asking…";
    const req = startRequest(`Asking ${text2cypher.model || "the model"} to write Cypher`);
    try {
      const r = await fetch("/cypher", {
        method: "POST",
        headers: { Accept: "application/json", "Content-Type": "application/json", ...dbHeader() },
        body: JSON.stringify(DrevoQueryHistory.fromTextRequest(question)),
        signal: req.controller.signal,
      });
      const text = await r.text();
      finishRequest(req);
      if (!r.ok) {
        status(`Ask failed: ${Report.errorMessage(text)}`, "error");
        return;
      }
      const { cypher, answered } = DrevoQueryHistory.generatedCypher(JSON.parse(text));
      if (!answered) {
        status(
          cypher
            ? `The model could not answer from this graph's schema: ${cypher.replace(/^\/\/\s*/, "")}`
            : "The model returned no query."
        );
        return;
      }
      setEditorText(cypher);
      $input.focus();
      status("Generated Cypher is in the editor: review it, then press Ctrl/Cmd+Enter to run.", "ok");
    } catch (e) {
      if (!reportStopped(req, e)) status(`Ask failed: ${e.message}`, "error");
    } finally {
      finishRequest(req);
      $askButton.removeAttribute("aria-busy");
      $askButton.textContent = "Ask";
    }
  }
  $askButton.addEventListener("click", askQuestion);

  // ── Bootstrap ──────────────────────────────────────────────────────
  $form.addEventListener("submit", (e) => {
    e.preventDefault();
    const q = $input.value.trim();
    if (!q) return;
    rememberQuery(q);
    // A bare `USE <name>` just switches the active database (like the
    // picker) - no query to run.
    const bareUse = q.match(BARE_USE_RE);
    if (bareUse) {
      switchDatabase(bareUse[1]);
      return;
    }
    // Dual-mode: a Cypher clause keyword routes to the executor; plain
    // text is a full-text search.
    if (looksLikeCypher(q)) {
      runCypher(q).then((ok) => {
        // `CREATE DATABASE` / `USE` may have changed the catalog - refresh
        // the picker so a newly created database appears.
        if (DB_ADMIN_RE.test(q)) loadDatabases();
        // A successful graph write invalidates the client-side sample cache;
        // re-fetch the overview so deleted/changed nodes and edges disappear
        // instead of lingering until a hard reload (issue #433).
        if (ok && isGraphWrite(q)) loadOverview();
      });
    } else runSearch(q);
  });

  $colorBy.addEventListener("change", () => setColorBy($colorBy.value));

  // Label chips: filter as you type; toggle between the top labels and all.
  $kindFilter.addEventListener("input", renderKindChips);
  $kindMore.addEventListener("click", () => {
    kindsExpanded = !kindsExpanded;
    renderKindChips();
  });

  // Re-render (from cache, no re-fetch) when the node limit changes.
  if ($nodeLimit) {
    $nodeLimit.addEventListener("change", () => {
      showView("graph");
      renderSample();
    });
  }

  // Explicit "refresh from server": re-fetch /export/overview and rebuild the
  // cache, so a graph mutated by another client (e.g. over Bolt) shows its
  // current state without a full page reload (issue #433).
  if ($graphRefresh) {
    $graphRefresh.addEventListener("click", () => {
      activeKind = null;
      showView("graph");
      loadOverview();
    });
  }

  // ── Live overview (GET /events) ──────────────────────────────────
  // With "Live" on, the overview reloads when the graph changes. A burst
  // of changes (an import, a long transaction) reloads once; while a query
  // or search result is on screen it stays put and Refresh is marked stale
  // instead.
  let liveSource = null;
  const liveRefresh = Live.createCoalescer({
    delayMs: 800,
    run: () => {
      if (Live.changeAction(overviewShown) === "refresh") return loadOverview();
      markStale(true);
      return Promise.resolve();
    },
  });

  function markStale(stale) {
    if (!$graphRefresh) return;
    $graphRefresh.classList.toggle("stale", stale);
    $graphRefresh.title = stale
      ? "The graph changed since this was drawn: re-fetch it"
      : "Re-fetch the graph from the server (discard the client-side sample cache)";
  }

  function openLiveStream() {
    closeLiveStream();
    liveSource = new EventSource(Live.eventsUrl(currentDb));
    for (const type of Live.CHANGE_EVENTS) {
      liveSource.addEventListener(type, () => liveRefresh.poke());
    }
  }

  function closeLiveStream() {
    if (liveSource) liveSource.close();
    liveSource = null;
    liveRefresh.cancel();
  }

  function setLive(on) {
    if ($graphLive) $graphLive.checked = on;
    Live.writeLivePref(safeLocalStorage(), on);
    if (on) openLiveStream();
    else closeLiveStream();
  }

  // localStorage, or null where reading it throws (blocked site data).
  function safeLocalStorage() {
    try {
      return window.localStorage;
    } catch (e) {
      return null;
    }
  }

  if ($graphLive) {
    $graphLive.addEventListener("change", () => setLive($graphLive.checked));
  }

  // Light / dark theme toggle.
  if ($themeToggle) {
    $themeToggle.addEventListener("click", () =>
      applyTheme(currentTheme() === "dark" ? "light" : "dark")
    );
  }

  // Storage panel - open / close / refresh.
  $viewTabs.addEventListener("click", (e) => {
    const tab = e.target.closest("[data-view]");
    if (tab) showView(tab.dataset.view);
  });
  $copyCsv.addEventListener("click", copyCsv);
  if ($storageToggle) $storageToggle.addEventListener("click", openStorage);
  if ($storageClose) $storageClose.addEventListener("click", closeStorage);
  if ($storageShrink) $storageShrink.addEventListener("click", doShrink);
  if ($storageBenchRun) $storageBenchRun.addEventListener("click", doBenchmark);
  if ($storageBackupFull) $storageBackupFull.addEventListener("click", () => takeBackup("full"));
  if ($storageBackupIncr) {
    $storageBackupIncr.addEventListener("click", () => takeBackup("incremental"));
  }
  if ($storageModal) {
    // Click on the dimmed backdrop (outside the dialog) closes.
    $storageModal.addEventListener("click", (e) => {
      if (e.target === $storageModal) closeStorage();
    });
  }
  if ($settingsToggle) $settingsToggle.addEventListener("click", openSettings);
  if ($settingsClose) $settingsClose.addEventListener("click", closeSettings);
  if ($settingsRefresh) {
    $settingsRefresh.addEventListener("click", () => {
      loadEmbeddingsConfig();
      loadText2CypherConfig();
      loadSlowQueryConfig();
    });
  }
  if ($embSave) $embSave.addEventListener("click", saveEmbeddingsConfig);
  if ($t2cSave) $t2cSave.addEventListener("click", saveText2CypherConfig);
  if ($slowSave) $slowSave.addEventListener("click", saveSlowQueryConfig);
  if ($settingsModal) {
    $settingsModal.addEventListener("click", (e) => {
      if (e.target === $settingsModal) closeSettings();
    });
  }
  if ($reportToggle) $reportToggle.addEventListener("click", () => openReport());
  if ($reportClose) $reportClose.addEventListener("click", closeReport);
  if ($reportNote) $reportNote.addEventListener("input", renderReportBody);
  if ($reportBody) $reportBody.addEventListener("input", () => { reportBodyEdited = true; });
  if ($reportCopyShot) {
    $reportCopyShot.addEventListener("click", async () => {
      setReportMsg((await copyScreenshot()) ? "Screenshot copied." : "Could not copy the screenshot.",
        "ok");
    });
  }
  if ($reportDownload) $reportDownload.addEventListener("click", downloadReport);
  if ($reportOpen) $reportOpen.addEventListener("click", openIssue);
  if ($reportModal) {
    $reportModal.addEventListener("click", (e) => {
      if (e.target === $reportModal) closeReport();
    });
  }
  document.addEventListener("keydown", (e) => {
    if (e.key === "Escape" && $storageModal && !$storageModal.hidden) closeStorage();
    if (e.key === "Escape" && $settingsModal && !$settingsModal.hidden) closeSettings();
    if (e.key === "Escape" && $reportModal && !$reportModal.hidden) closeReport();
    if (e.key === "Escape" && $newDbModal && !$newDbModal.hidden) closeNewDatabase();
    if (e.key === "Escape" && !$historyMenu.hidden) closeHistoryMenu();
    if (e.key === "Escape" && !$nodeMenu.hidden) closeNodeMenu();
  });
  setInterval(pollProblems, PROBLEM_POLL_MS);

  // Start: ask who is signed in first; load the graph only when the server
  // lets this browser in.
  let started = false;
  async function start() {
    if (started) return;
    started = true;
    initTheme();
    const auth = await checkAuth();
    if (auth.view === "sign-in") return showSignIn();
    if (auth.view === "change-password") return showChangePassword(auth.user, true);
    showUser(auth.user);
    initCytoscape();
    loadServerInfo();
    loadDatabases();
    loadOverview();
    if (Live.readLivePref(safeLocalStorage())) setLive(true);
    pollProblems();
  }
  document.addEventListener("DOMContentLoaded", start);
  // Some bundlers / browsers race: if DOMContentLoaded already fired,
  // initialise immediately.
  if (document.readyState !== "loading") start();
})();
