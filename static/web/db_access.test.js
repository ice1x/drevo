// Unit tests for the database-access helpers in db_access.js.
// Run with `node --test static/web/*.test.js` (the `web-assets` CI job); no DOM, no deps.
"use strict";

const test = require("node:test");
const assert = require("node:assert/strict");
const {
  READ_ONLY,
  isReadOnly,
  optionLabel,
  canCreateDatabases,
  writeBlockedReason,
  layoutText,
  createRequest,
} = require("./db_access.js");

const info = {
  databases: ["drevo", "erp"],
  default: "drevo",
  access: { drevo: "read-write", erp: "read-only" },
  read_only_server: false,
};
const readOnlyServer = { ...info, access: { drevo: "read-only", erp: "read-only" }, read_only_server: true };

test("read-only is the access SHOW DATABASES reports", () => {
  assert.equal(READ_ONLY, "read-only");
});

test("isReadOnly follows each database's access", () => {
  assert.equal(isReadOnly(info, "erp"), true);
  assert.equal(isReadOnly(info, "drevo"), false);
  assert.equal(isReadOnly(info, "unknown"), false);
});

test("every database of a read-only server is read-only", () => {
  assert.equal(isReadOnly({ ...readOnlyServer, access: {} }, "drevo"), true);
});

test("a server that does not report access is read-write", () => {
  assert.equal(isReadOnly({ databases: ["drevo"], default: "drevo" }, "drevo"), false);
  assert.equal(isReadOnly(null, "drevo"), false);
  assert.equal(isReadOnly({ access: "nope" }, "drevo"), false);
});

test("optionLabel marks read-only databases", () => {
  assert.equal(optionLabel(info, "erp"), "erp (read-only)");
  assert.equal(optionLabel(info, "drevo"), "drevo");
});

test("databases cannot be created on a read-only server", () => {
  assert.equal(canCreateDatabases(info), true);
  assert.equal(canCreateDatabases(readOnlyServer), false);
  assert.equal(canCreateDatabases(undefined), true);
});

test("writeBlockedReason says why writes are unavailable", () => {
  assert.equal(writeBlockedReason(info, "drevo"), null);
  assert.equal(writeBlockedReason(info, "erp"), "Database “erp” is read-only.");
  assert.equal(writeBlockedReason(readOnlyServer, "drevo"), "The server is read-only.");
});

// ── Layout (#927 phase 4): where each database keeps its values and
// relationships, as GET /databases reports it, and what the New database
// dialog sends.

const tracker = {
  ...info,
  databases: ["drevo", "triage", "archive"],
  layout: {
    drevo: { storage: "disk", relationships: "disk" },
    triage: { storage: "disk", relationships: "memory" },
    archive: { storage: "memory", relationships: "memory" },
  },
};

test("layoutText says where a database keeps its values and relationships", () => {
  assert.equal(layoutText(tracker, "drevo"), "values and relationships on disk");
  assert.equal(layoutText(tracker, "triage"), "values on disk, relationships in memory");
  assert.equal(layoutText(tracker, "archive"), "everything in memory");
});

test("layoutText is null when the server does not report a layout", () => {
  assert.equal(layoutText(info, "drevo"), null);
  assert.equal(layoutText(tracker, "unknown"), null);
  assert.equal(layoutText(null, "drevo"), null);
});

test("createRequest sends only the choices made", () => {
  assert.deepEqual(createRequest(" sprint ", "", ""), { name: "sprint" });
  assert.deepEqual(createRequest("archive", "memory", ""), { name: "archive", storage: "memory" });
  assert.deepEqual(createRequest("triage", "disk", "memory"), {
    name: "triage",
    storage: "disk",
    relationships: "memory",
  });
  assert.deepEqual(createRequest("backlog", "disk", ""), { name: "backlog", storage: "disk" });
});

test("createRequest drops a relationships choice without storage on disk", () => {
  assert.deepEqual(createRequest("archive", "memory", "disk"), { name: "archive", storage: "memory" });
  assert.deepEqual(createRequest("sprint", "", "memory"), { name: "sprint" });
});

test("createRequest refuses an empty name", () => {
  assert.equal(createRequest("   ", "disk", "disk"), null);
});
