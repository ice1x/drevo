//! Phase 15 task `00092` - Web UI handlers.
//!
//! Embedded HTML / JS / CSS for the `drevo browser` - a minimal
//! Cytoscape.js graph explorer served by the same `axum` router
//! that backs the HTTP API. Assets live at `static/web/` and are
//! baked into the binary via [`include_str!`] so the deployed
//! `drevo-server` is self-contained - no separate `static/`
//! directory to ship alongside.
//!
//! ## Routes wired by [`crate::native_api::build_native_router`]
//!
//! - `GET /ui` → `index.html` (`text/html; charset=utf-8`)
//! - `GET /ui/app.js` → `app.js` (`text/javascript; charset=utf-8`)
//! - `GET /ui/graph_math.js` → `graph_math.js` (`text/javascript; charset=utf-8`)
//! - `GET /ui/big_layout.js` → `big_layout.js` (`text/javascript; charset=utf-8`)
//! - `GET /ui/report.js` → `report.js` (`text/javascript; charset=utf-8`)
//! - `GET /ui/transactions_view.js` → `transactions_view.js` (`text/javascript; charset=utf-8`)
//! - `GET /ui/backups_view.js` → `backups_view.js` (`text/javascript; charset=utf-8`)
//! - `GET /ui/db_access.js` → `db_access.js` (`text/javascript; charset=utf-8`)
//! - `GET /ui/live_refresh.js` → `live_refresh.js` (`text/javascript; charset=utf-8`)
//! - `GET /ui/results_view.js` → `results_view.js` (`text/javascript; charset=utf-8`)
//! - `GET /ui/query_history.js` → `query_history.js` (`text/javascript; charset=utf-8`)
//! - `GET /ui/auth.js` → `auth.js` (`text/javascript; charset=utf-8`)
//! - `GET /ui/styles.css` → `styles.css` (`text/css; charset=utf-8`)
//! - `GET /ui/vendor/LICENSES.txt` → licence notices of the vendored libraries
//! - `GET /ui/vendor/cytoscape.min.js` → Cytoscape.js core
//! - `GET /ui/vendor/layout-base.js` → fcose dep
//! - `GET /ui/vendor/cose-base.js` → fcose dep
//! - `GET /ui/vendor/cytoscape-fcose.js` → fcose physics layout extension
//! - `GET /ui/vendor/d3-dispatch.min.js`, `d3-quadtree.min.js`, `d3-timer.min.js`,
//!   `d3-force.min.js` → the force simulation behind the layout of a large graph
//!
//! Cytoscape.js and its `fcose` layout extension are **vendored** under
//! `static/web/vendor/` and baked into the binary alongside the rest of
//! the UI - they are NOT loaded from a public CDN. Earlier revisions
//! pulled them from `unpkg.com`, but that breaks the WebUI in any
//! environment where the CDN is unreachable: offline boxes, locked-down
//! networks, and privacy browsers (Brave Shields blocks `unpkg.com` by
//! default), leaving the graph canvas stuck on "connecting…". Serving the
//! libraries same-origin makes the container fully self-contained - the
//! WebUI works the instant `/ui` loads, no third-party request required.
//!
//! ## Why embed via `include_str!` instead of `ServeDir`?
//!
//! `tower-http::ServeDir` requires the binary to know where its
//! `static/` directory lives at runtime - fine in a container, awkward
//! in the `drevo-server` distribution model that already ships as a
//! single statically-linked binary. Embedding keeps that model intact.
//! The assets are ~10 KB total - negligible binary-size cost.
//!
//! ## Note on port 7474
//!
//! README task `00092` mentions "port 7474" - that's the canonical
//! Neo4j Browser port and the documented suggestion for a stand-alone
//! UI listener. This implementation deliberately serves `/ui` on the
//! **same** `axum` listener as the HTTP API (default `8080` via
//! `DREVO_PORT`); a separate-listener variant can land later if a
//! user actually has both endpoints in a real Neo4j-shaped
//! deployment. Same-origin keeps `fetch('/search/fts', …)` from
//! tripping CORS, which is the bigger ergonomic win.

use axum::http::header;
use axum::response::{IntoResponse, Redirect, Response};

/// `index.html` body - embedded at compile time.
const INDEX_HTML: &str = include_str!("../static/web/index.html");

/// `app.js` body - embedded at compile time.
const APP_JS: &str = include_str!("../static/web/app.js");

/// `graph_math.js` body - pure, DOM-free geometry helpers used by `app.js`,
/// embedded at compile time. Unit-tested separately by `graph_math.test.js`
/// (`node --test`, the `web-assets` CI job).
const GRAPH_MATH_JS: &str = include_str!("../static/web/graph_math.js");

/// `big_layout.js` body - the layout of a large graph (a force simulation
/// computed in short steps, then a pass that leaves no two nodes or titles
/// overlapping), used by `app.js`. Unit-tested by `big_layout.test.js`
/// under `node --test`.
const BIG_LAYOUT_JS: &str = include_str!("../static/web/big_layout.js");

/// `report.js` body - pure helpers for problem toasts and the "Report a
/// problem" GitHub issue (#552), used by `app.js`. Unit-tested by
/// `report.test.js` under `node --test`.
const REPORT_JS: &str = include_str!("../static/web/report.js");

/// `transactions_view.js` body - pure helpers for the Storage panel's list
/// of running transactions, used by `app.js`. Unit-tested by
/// `transactions_view.test.js` under `node --test`.
const TRANSACTIONS_VIEW_JS: &str = include_str!("../static/web/transactions_view.js");

/// `backups_view.js` body - pure helpers for the Storage panel's physical
/// backups, used by `app.js`. Unit-tested by `backups_view.test.js` under
/// `node --test`.
const BACKUPS_VIEW_JS: &str = include_str!("../static/web/backups_view.js");

/// `db_access.js` body - pure helpers for marking read-only databases in the
/// top bar, used by `app.js`. Unit-tested by `db_access.test.js` under
/// `node --test`.
const DB_ACCESS_JS: &str = include_str!("../static/web/db_access.js");

/// `live_refresh.js` body - pure helpers for the live overview (the
/// `GET /events` URL, change coalescing, the remembered switch), used by
/// `app.js`. Unit-tested by `live_refresh.test.js` under `node --test`.
const LIVE_REFRESH_JS: &str = include_str!("../static/web/live_refresh.js");

/// `results_view.js` body - pure helpers for the Table / JSON result views
/// (cell formatting, the view a result opens in, CSV), embedded at compile
/// time. Unit-tested separately by `results_view.test.js` under `node --test`.
const RESULTS_VIEW_JS: &str = include_str!("../static/web/results_view.js");

/// `query_history.js` body - pure helpers for the query editor (the
/// per-browser query history and the key that runs a query), embedded at
/// compile time. Unit-tested separately by `query_history.test.js`.
const QUERY_HISTORY_JS: &str = include_str!("../static/web/query_history.js");

/// `auth.js` body - pure sign-in helpers (which screen to show after
/// `/auth/me`, sign-in error messages, the password-change request), embedded
/// at compile time. Unit-tested separately by `auth.test.js`.
const AUTH_JS: &str = include_str!("../static/web/auth.js");

/// `styles.css` body - embedded at compile time.
const STYLES_CSS: &str = include_str!("../static/web/styles.css");

/// The licence notices of the libraries below: each vendored file with its
/// package, version, licence and copyright line, and the licence text.
const VENDOR_LICENSES: &str = include_str!("../static/web/vendor/LICENSES.txt");

/// Cytoscape.js core (`cytoscape@3.30.2`) - vendored, embedded at compile time.
const VENDOR_CYTOSCAPE: &str = include_str!("../static/web/vendor/cytoscape.min.js");

/// `layout-base@2.0.1` - fcose transitive dep, embedded at compile time.
const VENDOR_LAYOUT_BASE: &str = include_str!("../static/web/vendor/layout-base.js");

/// `cose-base@2.2.0` - fcose dep (needs `layout-base`), embedded at compile time.
const VENDOR_COSE_BASE: &str = include_str!("../static/web/vendor/cose-base.js");

/// `cytoscape-fcose@2.2.0` - fcose physics layout, embedded at compile time.
const VENDOR_FCOSE: &str = include_str!("../static/web/vendor/cytoscape-fcose.js");

/// `webcola@3.4.0` - the WebCola constraint-solver, embedded at compile time.
/// Backs the live force layout (`cytoscape-cola`) used for Neo4j-Browser-style
/// drag interaction: dragging a node tugs its neighbours via the running sim.
const VENDOR_COLA: &str = include_str!("../static/web/vendor/cola.min.js");

/// `cytoscape-cola@2.5.1` - the Cytoscape adapter for WebCola, embedded at
/// compile time. Registers the `cola` layout; needs the `cola` global first.
const VENDOR_CYTOSCAPE_COLA: &str = include_str!("../static/web/vendor/cytoscape-cola.js");

/// `d3-force@3.0.0` - the force simulation `big_layout.js` arranges a large
/// graph with, embedded at compile time. It needs the three modules below
/// loaded first.
const VENDOR_D3_FORCE: &str = include_str!("../static/web/vendor/d3-force.min.js");

/// `d3-dispatch@3.0.1` - events of the d3-force simulation.
const VENDOR_D3_DISPATCH: &str = include_str!("../static/web/vendor/d3-dispatch.min.js");

/// `d3-quadtree@3.0.1` - the spatial index d3-force finds nearby nodes with.
const VENDOR_D3_QUADTREE: &str = include_str!("../static/web/vendor/d3-quadtree.min.js");

/// `d3-timer@3.0.1` - the timer of the d3-force simulation.
const VENDOR_D3_TIMER: &str = include_str!("../static/web/vendor/d3-timer.min.js");

/// `GET /ui` → serve the HTML shell.
pub async fn serve_index() -> Response {
    asset_response(INDEX_HTML, "text/html; charset=utf-8")
}

/// `GET /ui/app.js` → serve the client JS.
pub async fn serve_app_js() -> Response {
    asset_response(APP_JS, "text/javascript; charset=utf-8")
}

/// `GET /ui/graph_math.js` → serve the pure geometry helpers `app.js` depends on.
pub async fn serve_graph_math_js() -> Response {
    asset_response(GRAPH_MATH_JS, "text/javascript; charset=utf-8")
}

/// `GET /ui/big_layout.js` → serve the large-graph layout `app.js` depends on.
pub async fn serve_big_layout_js() -> Response {
    asset_response(BIG_LAYOUT_JS, "text/javascript; charset=utf-8")
}

/// `GET /ui/report.js` → serve the problem-report helpers `app.js` depends on.
pub async fn serve_report_js() -> Response {
    asset_response(REPORT_JS, "text/javascript; charset=utf-8")
}

/// `GET /ui/transactions_view.js` → serve the running-transactions helpers
/// `app.js` depends on.
pub async fn serve_transactions_view_js() -> Response {
    asset_response(TRANSACTIONS_VIEW_JS, "text/javascript; charset=utf-8")
}

/// `GET /ui/backups_view.js` → serve the physical-backup helpers `app.js`
/// depends on.
pub async fn serve_backups_view_js() -> Response {
    asset_response(BACKUPS_VIEW_JS, "text/javascript; charset=utf-8")
}

/// `GET /ui/db_access.js` → serve the database-access helpers `app.js`
/// depends on.
pub async fn serve_db_access_js() -> Response {
    asset_response(DB_ACCESS_JS, "text/javascript; charset=utf-8")
}

/// `GET /ui/live_refresh.js` → serve the live-overview helpers `app.js`
/// depends on.
pub async fn serve_live_refresh_js() -> Response {
    asset_response(LIVE_REFRESH_JS, "text/javascript; charset=utf-8")
}

/// `GET /ui/results_view.js` → serve the result-view helpers `app.js` depends on.
pub async fn serve_results_view_js() -> Response {
    asset_response(RESULTS_VIEW_JS, "text/javascript; charset=utf-8")
}

/// `GET /ui/query_history.js` → serve the query-editor helpers `app.js` depends on.
pub async fn serve_query_history_js() -> Response {
    asset_response(QUERY_HISTORY_JS, "text/javascript; charset=utf-8")
}

/// `GET /ui/auth.js` → serve the sign-in helpers `app.js` depends on.
pub async fn serve_auth_js() -> Response {
    asset_response(AUTH_JS, "text/javascript; charset=utf-8")
}

/// `GET /ui/styles.css` → serve the stylesheet.
pub async fn serve_styles_css() -> Response {
    asset_response(STYLES_CSS, "text/css; charset=utf-8")
}

/// `GET /ui/vendor/LICENSES.txt` → the licence notices of the vendored
/// libraries, so they travel with every copy of the binary.
pub async fn serve_vendor_licenses() -> Response {
    asset_response(VENDOR_LICENSES, "text/plain; charset=utf-8")
}

/// `GET /ui/vendor/cytoscape.min.js` → serve the vendored Cytoscape core.
pub async fn serve_vendor_cytoscape() -> Response {
    vendor_response(VENDOR_CYTOSCAPE)
}

/// `GET /ui/vendor/layout-base.js` → serve the vendored fcose dep.
pub async fn serve_vendor_layout_base() -> Response {
    vendor_response(VENDOR_LAYOUT_BASE)
}

/// `GET /ui/vendor/cose-base.js` → serve the vendored fcose dep.
pub async fn serve_vendor_cose_base() -> Response {
    vendor_response(VENDOR_COSE_BASE)
}

/// `GET /ui/vendor/cytoscape-fcose.js` → serve the vendored fcose layout.
pub async fn serve_vendor_fcose() -> Response {
    vendor_response(VENDOR_FCOSE)
}

/// `GET /ui/vendor/cola.min.js` → serve the vendored WebCola solver.
pub async fn serve_vendor_cola() -> Response {
    vendor_response(VENDOR_COLA)
}

/// `GET /ui/vendor/cytoscape-cola.js` → serve the vendored cola adapter.
pub async fn serve_vendor_cytoscape_cola() -> Response {
    vendor_response(VENDOR_CYTOSCAPE_COLA)
}

/// `GET /ui/vendor/d3-force.min.js` → serve the vendored force simulation.
pub async fn serve_vendor_d3_force() -> Response {
    vendor_response(VENDOR_D3_FORCE)
}

/// `GET /ui/vendor/d3-dispatch.min.js` → serve a module d3-force needs.
pub async fn serve_vendor_d3_dispatch() -> Response {
    vendor_response(VENDOR_D3_DISPATCH)
}

/// `GET /ui/vendor/d3-quadtree.min.js` → serve a module d3-force needs.
pub async fn serve_vendor_d3_quadtree() -> Response {
    vendor_response(VENDOR_D3_QUADTREE)
}

/// `GET /ui/vendor/d3-timer.min.js` → serve a module d3-force needs.
pub async fn serve_vendor_d3_timer() -> Response {
    vendor_response(VENDOR_D3_TIMER)
}

/// Redirect `GET /ui/` (trailing slash) to `/ui` so links inside
/// `index.html` resolve against a stable prefix. Without this,
/// `<script src="/ui/app.js">` is correct from `/ui` but loads
/// `/ui/ui/app.js` if the browser arrived at `/ui/`.
pub async fn redirect_ui_slash() -> Redirect {
    Redirect::permanent("/ui")
}

/// Serve a vendored JavaScript library. Unlike [`asset_response`]'s
/// `no-cache`, the third-party bundles are large (~700 KB combined) and
/// version-pinned, so a short positive TTL avoids re-downloading them on
/// every navigation while still letting a version bump propagate within
/// the hour after a rebuild.
fn vendor_response(body: &'static str) -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/javascript; charset=utf-8"),
            (header::CACHE_CONTROL, "public, max-age=3600"),
        ],
        body,
    )
        .into_response()
}

fn asset_response(body: &'static str, content_type: &'static str) -> Response {
    (
        [
            (header::CONTENT_TYPE, content_type),
            // Short cache: the assets are bundled into the binary,
            // but a `cargo build` rotates them - telling the browser
            // to revalidate on every navigation avoids the "I
            // rebuilt the server and the UI didn't change" surprise
            // during local development. Production deployments
            // can layer a CDN with a longer TTL in front.
            (header::CACHE_CONTROL, "no-cache"),
        ],
        body,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_index_references_required_dom_elements() {
        // Every id the front-end script reaches for via
        // `getElementById` must be present in the HTML - otherwise
        // the UI silently breaks at runtime.
        for needle in [
            "id=\"search-form\"",
            "id=\"search-input\"",
            "id=\"results-list\"",
            "id=\"server-info\"",
            "id=\"cy\"",
            "id=\"inspector-body\"",
            "id=\"status-text\"",
            "id=\"toasts\"",
            "id=\"report-toggle\"",
            "id=\"report-modal\"",
            "id=\"view-tabs\"",
            "id=\"table-view\"",
            "id=\"json-view\"",
            "id=\"copy-csv\"",
            "id=\"history-toggle\"",
            "id=\"history-menu\"",
            "id=\"ask-button\"",
            "id=\"kind-filter\"",
            "id=\"kind-more\"",
            "id=\"type-chips\"",
            "id=\"color-by\"",
            "id=\"color-legend\"",
            "id=\"stop-request\"",
            "id=\"node-menu\"",
            "id=\"sign-in-modal\"",
            "id=\"user-menu\"",
        ] {
            assert!(
                INDEX_HTML.contains(needle),
                "index.html must contain `{needle}` - app.js depends on it"
            );
        }
    }

    #[test]
    fn embedded_app_js_wires_database_picker() {
        // The multi-database catalog is reachable from the Web UI: a picker
        // in the header lists databases, a "+" creates one, and every API
        // call carries the selected database in the `X-Drevo-Database`
        // header. Lock the wiring in at the embedded-asset layer.
        assert!(
            INDEX_HTML.contains("id=\"db-select\"") && INDEX_HTML.contains("id=\"db-new\""),
            "index.html must contain the database picker controls"
        );
        assert!(
            APP_JS.contains("loadDatabases") && APP_JS.contains("switchDatabase"),
            "app.js must load and switch databases"
        );
        assert!(
            APP_JS.contains("/databases"),
            "app.js must call the /databases endpoint"
        );
        assert!(
            APP_JS.contains("X-Drevo-Database"),
            "app.js must send the database selector header on API calls"
        );
        // The New database dialog offers where values and relationships go
        // (#973), and sends the choice through the tested helper.
        for id in [
            "newdb-modal",
            "newdb-name",
            "newdb-storage",
            "newdb-relationships",
        ] {
            assert!(
                INDEX_HTML.contains(&format!("id=\"{id}\"")),
                "index.html must contain #{id}"
            );
        }
        assert!(
            APP_JS.contains("DbAccess.createRequest") && APP_JS.contains("DbAccess.layoutText"),
            "app.js must build the create request and show the layout with db_access.js"
        );
    }

    #[test]
    fn embedded_app_js_humanizes_epoch_timestamps() {
        // The node/edge inspector must render epoch-millis timestamps
        // (created_at / updated_at, stored as i64 and sent raw over the
        // wire) as human-readable dates rather than raw integers, keeping
        // the raw value in a tooltip. Formatting lives in the UI (browser
        // `Date`) so the engine stays free of a date-time dependency; the
        // DOM-free results_view.js does it, tested under node.
        assert!(
            RESULTS_VIEW_JS.contains("function propertyValue")
                && RESULTS_VIEW_JS.contains("TIME_KEY_RE"),
            "results_view.js must format inspector timestamps"
        );
        assert!(
            APP_JS.contains("DrevoResultsView.propertyValue("),
            "app.js must humanize timestamps in the inspector through propertyValue"
        );
    }

    #[test]
    fn embedded_ui_never_labels_nodes_with_placeholder_titles() {
        // Untitled nodes carry a synthesised `__cypher__:<Label>:<uuid>`
        // title (#545). The graph, results, inspector and tooltips label
        // nodes through `nodeLabel`, which falls back to `name` & co.
        assert!(GRAPH_MATH_JS.contains("function nodeLabel"));
        assert!(GRAPH_MATH_JS.contains("__cypher__:"));
        assert!(APP_JS.contains("DrevoGraphMath.nodeLabel("));
        assert!(
            !APP_JS.contains("node.title ||") && !APP_JS.contains("n.title ||"),
            "app.js must not fall back on a raw node title"
        );
    }

    #[test]
    fn embedded_app_js_routes_cypher_database_admin() {
        // The Cypher bar must route the catalog admin commands to /cypher
        // (not FTS): SHOW DATABASES and USE are added to the Cypher keyword
        // detector, a bare `USE <name>` switches the picker client-side, and
        // admin queries refresh the database list afterwards.
        assert!(
            APP_JS.contains("SHOW\\s+DATABASES") && APP_JS.contains("BARE_USE_RE"),
            "app.js must detect SHOW DATABASES and bare USE in the query bar"
        );
        assert!(
            APP_JS.contains("DB_ADMIN_RE") && APP_JS.contains("loadDatabases()"),
            "app.js must refresh the database picker after admin commands"
        );
    }

    #[test]
    fn embedded_index_references_local_app_js_and_styles_css() {
        assert!(INDEX_HTML.contains("/ui/app.js"));
        assert!(INDEX_HTML.contains("/ui/styles.css"));
    }

    #[test]
    fn embedded_index_has_an_inline_emoji_favicon() {
        // The favicon is the 🎄 code point (U+1F384) as an inline SVG *text*
        // glyph in a data: URI - no vendor artwork shipped (the browser draws
        // it with the viewer's font), no file, no external origin. Guards
        // against it being dropped and against it regressing to a fetched icon.
        assert!(
            INDEX_HTML.contains("rel=\"icon\""),
            "index.html must declare a favicon"
        );
        assert!(
            INDEX_HTML.contains("data:image/svg+xml") && INDEX_HTML.contains("%F0%9F%8E%84"),
            "the favicon must be the inline SVG 🎄 code point, not a fetched asset"
        );
    }

    #[test]
    fn embedded_index_loads_cytoscape_from_local_vendor() {
        // Cytoscape.js is vendored same-origin under /ui/vendor/, NOT
        // pulled from a public CDN - see the module docs for why (Brave
        // Shields / offline / locked-down networks broke the CDN load).
        assert!(
            INDEX_HTML.contains("/ui/vendor/cytoscape.min.js"),
            "index.html must load the vendored Cytoscape core from /ui/vendor/"
        );
    }

    #[test]
    fn embedded_index_has_no_external_asset_sources() {
        // Guard against a future copy-paste re-introducing a CDN-loaded
        // <script>/<link>. Any third-party (or protocol-relative) origin
        // re-creates the "connecting…" failure on networks that block it.
        // We check actual `src=`/`href=` values, not prose comments (which
        // legitimately mention unpkg.com to explain *why* it was dropped).
        for ext in [
            "src=\"http",
            "src='http",
            "src=\"//",
            "href=\"http",
            "href='http",
            "href=\"//",
        ] {
            assert!(
                !INDEX_HTML.contains(ext),
                "index.html must not load assets from an external origin (`{ext}`) - vendor them locally"
            );
        }
    }

    #[test]
    fn vendored_libraries_are_embedded_and_nonempty() {
        // The four bundles must actually be baked into the binary, in the
        // dependency order app.js relies on (core, then layout-base →
        // cose-base → fcose).
        assert!(
            VENDOR_CYTOSCAPE.len() > 100_000 && VENDOR_CYTOSCAPE.contains("cytoscape"),
            "Cytoscape core bundle missing or truncated"
        );
        assert!(
            VENDOR_LAYOUT_BASE.len() > 10_000,
            "layout-base bundle missing"
        );
        assert!(VENDOR_COSE_BASE.len() > 10_000, "cose-base bundle missing");
        assert!(
            VENDOR_FCOSE.len() > 10_000 && VENDOR_FCOSE.contains("fcose"),
            "cytoscape-fcose bundle missing or truncated"
        );
        // cola (WebCola + adapter) backs the live drag simulation.
        assert!(VENDOR_COLA.len() > 10_000, "cola (webcola) bundle missing");
        assert!(
            VENDOR_CYTOSCAPE_COLA.len() > 5_000 && VENDOR_CYTOSCAPE_COLA.contains("cola"),
            "cytoscape-cola bundle missing or truncated"
        );
    }

    #[test]
    fn embedded_index_loads_cola_for_live_drag() {
        // The live-drag force layout needs WebCola + the cytoscape-cola
        // adapter, vendored same-origin and loaded after the Cytoscape core.
        assert!(
            INDEX_HTML.contains("/ui/vendor/cola.min.js")
                && INDEX_HTML.contains("/ui/vendor/cytoscape-cola.js"),
            "index.html must load the vendored cola libraries for live drag"
        );
        let core = INDEX_HTML.find("/ui/vendor/cytoscape.min.js").unwrap();
        let cola = INDEX_HTML.find("/ui/vendor/cola.min.js").unwrap();
        let adapter = INDEX_HTML.find("/ui/vendor/cytoscape-cola.js").unwrap();
        assert!(
            core < cola && cola < adapter,
            "cola must load after the core, and the adapter after cola"
        );
    }

    #[test]
    fn embedded_app_js_live_drag_runs_cola_simulation() {
        // Dragging a node must run a live cola force simulation so connected
        // neighbours tug along (Neo4j-Browser parity).
        assert!(
            APP_JS.contains("name: \"cola\""),
            "app.js must run the cola layout for live drag"
        );
        assert!(
            APP_JS.contains("startLiveLayout") && APP_JS.contains("stopLiveLayout"),
            "app.js must start/stop the live simulation"
        );
        // The sim is armed on the first real `drag` (not on `grab`, which fires
        // on a bare click and would reshuffle the graph on mere selection - see
        // #437) and stopped on `free`. Because cytoscape-cola pins the dragged
        // node to the cursor via its own `grab` handler, app.js re-emits `grab`
        // when it starts the sim so the pin still takes and neighbours trail.
        assert!(
            APP_JS.contains("\"grab\"") && APP_JS.contains("\"free\""),
            "app.js must re-emit grab when the drag sim starts and stop it on free"
        );
        // Because cola registers its grab handler only when run() is called -
        // after this grab was already dispatched - app.js must re-emit grab so
        // cola pins the just-grabbed node to the cursor.
        assert!(
            APP_JS.contains(".emit(\"grab\")"),
            "app.js must re-emit grab so cola pins the dragged node (neighbours trail it continuously)"
        );
        assert!(
            APP_JS.contains("infinite: true"),
            "the live cola layout must run continuously (infinite) during drag"
        );
    }

    #[test]
    fn embedded_graph_math_module_backs_live_drag_spring() {
        // The live drag spring length is computed by the pure, unit-tested
        // graph_math.js module - not hardcoded in app.js (which regressed once
        // as `edgeLength: 150`, desynced from fcose's retuned 90, see #440).
        assert!(
            GRAPH_MATH_JS.contains("meanEdgeLength") && GRAPH_MATH_JS.contains("DrevoGraphMath"),
            "graph_math.js must export meanEdgeLength on DrevoGraphMath"
        );
        assert!(
            !GRAPH_MATH_JS.contains("document") && !GRAPH_MATH_JS.contains("window."),
            "graph_math.js must stay DOM-free so it is unit-testable under node"
        );
        assert!(
            APP_JS.contains("DrevoGraphMath.meanEdgeLength"),
            "app.js must derive the live spring length from graph_math.js"
        );
        assert!(
            !APP_JS.contains("edgeLength: 150"),
            "app.js must not hardcode the live spring length (it desyncs from the static layout)"
        );
        // index.html must load graph_math.js BEFORE app.js so DrevoGraphMath exists.
        let gm = INDEX_HTML
            .find("/ui/graph_math.js")
            .expect("index.html must load graph_math.js");
        let appjs = INDEX_HTML
            .find("/ui/app.js")
            .expect("index.html must load app.js");
        assert!(gm < appjs, "graph_math.js must load before app.js");
    }

    #[test]
    fn embedded_results_view_module_is_dom_free_and_loaded_before_app_js() {
        assert!(
            RESULTS_VIEW_JS.contains("DrevoResultsView") && RESULTS_VIEW_JS.contains("cellValue"),
            "results_view.js must export cellValue on DrevoResultsView"
        );
        assert!(
            !RESULTS_VIEW_JS.contains("document") && !RESULTS_VIEW_JS.contains("window."),
            "results_view.js must stay DOM-free so it is unit-testable under node"
        );
        let gm = INDEX_HTML
            .find("/ui/graph_math.js")
            .expect("index.html must load graph_math.js");
        let rv = INDEX_HTML
            .find("/ui/results_view.js")
            .expect("index.html must load results_view.js");
        let appjs = INDEX_HTML
            .find("/ui/app.js")
            .expect("index.html must load app.js");
        assert!(
            gm < rv && rv < appjs,
            "load order: graph_math.js, results_view.js, app.js"
        );
    }

    #[test]
    fn embedded_query_history_module_is_dom_free_and_loaded_before_app_js() {
        assert!(
            QUERY_HISTORY_JS.contains("DrevoQueryHistory")
                && QUERY_HISTORY_JS.contains("pushQuery"),
            "query_history.js must export pushQuery on DrevoQueryHistory"
        );
        assert!(
            !QUERY_HISTORY_JS.contains("document") && !QUERY_HISTORY_JS.contains("window."),
            "query_history.js must stay DOM-free so it is unit-testable under node"
        );
        let qh = INDEX_HTML
            .find("/ui/query_history.js")
            .expect("index.html must load query_history.js");
        let appjs = INDEX_HTML
            .find("/ui/app.js")
            .expect("index.html must load app.js");
        assert!(qh < appjs, "query_history.js must load before app.js");
    }

    #[test]
    fn embedded_live_refresh_module_is_dom_free_and_loaded_before_app_js() {
        assert!(
            LIVE_REFRESH_JS.contains("DrevoLiveRefresh")
                && LIVE_REFRESH_JS.contains("createCoalescer")
                && LIVE_REFRESH_JS.contains("/events"),
            "live_refresh.js must export createCoalescer on DrevoLiveRefresh"
        );
        assert!(
            !LIVE_REFRESH_JS.contains("document") && !LIVE_REFRESH_JS.contains("window."),
            "live_refresh.js must stay DOM-free so it is unit-testable under node"
        );
        let live = INDEX_HTML
            .find("/ui/live_refresh.js")
            .expect("index.html must load live_refresh.js");
        let appjs = INDEX_HTML
            .find("/ui/app.js")
            .expect("index.html must load app.js");
        assert!(live < appjs, "live_refresh.js must load before app.js");
        assert!(
            INDEX_HTML.contains("id=\"graph-live\""),
            "the overview panel must hold the Live switch"
        );
        assert!(
            APP_JS.contains("new EventSource(Live.eventsUrl(currentDb))"),
            "app.js must follow GET /events for the database being viewed"
        );
    }

    // A large overview (#822, #823, #824): the layout comes from
    // big_layout.js, computed in slices so the tab stays responsive, and the
    // node limit reaches 5000.
    #[test]
    fn embedded_big_layout_module_is_dom_free_and_loaded_before_app_js() {
        assert!(
            BIG_LAYOUT_JS.contains("DrevoBigLayout")
                && BIG_LAYOUT_JS.contains("function createLayout")
                && BIG_LAYOUT_JS.contains("function overlappingPairs"),
            "big_layout.js must export createLayout on DrevoBigLayout"
        );
        assert!(
            !BIG_LAYOUT_JS.contains("document") && !BIG_LAYOUT_JS.contains("window."),
            "big_layout.js must stay DOM-free so it is unit-testable under node"
        );
        let big = INDEX_HTML
            .find("/ui/big_layout.js")
            .expect("index.html must load big_layout.js");
        let appjs = INDEX_HTML
            .find("/ui/app.js")
            .expect("index.html must load app.js");
        assert!(big < appjs, "big_layout.js must load before app.js");
    }

    // The force simulation behind the large-graph layout is vendored like
    // the other libraries: four d3 files, loaded before big_layout.js.
    #[test]
    fn embedded_force_simulation_library_is_present_and_loaded_in_order() {
        for (name, body, version) in [
            ("d3-dispatch", VENDOR_D3_DISPATCH, "v3.0.1"),
            ("d3-quadtree", VENDOR_D3_QUADTREE, "v3.0.1"),
            ("d3-timer", VENDOR_D3_TIMER, "v3.0.1"),
            ("d3-force", VENDOR_D3_FORCE, "v3.0.0"),
        ] {
            assert!(
                body.starts_with(&format!("// https://d3js.org/{name}/ {version} ")),
                "{name} {version} must be vendored unmodified"
            );
        }
        assert!(
            VENDOR_D3_FORCE.contains("forceSimulation") && VENDOR_D3_FORCE.contains("forceCollide"),
            "d3-force bundle missing or truncated"
        );
        let at = |path: &str| {
            INDEX_HTML
                .find(path)
                .unwrap_or_else(|| panic!("index.html must load {path}"))
        };
        let force = at("/ui/vendor/d3-force.min.js");
        for dependency in [
            "/ui/vendor/d3-dispatch.min.js",
            "/ui/vendor/d3-quadtree.min.js",
            "/ui/vendor/d3-timer.min.js",
        ] {
            assert!(
                at(dependency) < force,
                "{dependency} must load before d3-force"
            );
        }
        let layout = at("/ui/big_layout.js");
        assert!(force < layout, "d3-force must load before big_layout.js");
        assert!(
            at("/ui/vendor/cola.min.js") < layout,
            "WebCola (overlap removal) must load before big_layout.js"
        );
        assert!(
            BIG_LAYOUT_JS.contains("d3.forceSimulation(") && BIG_LAYOUT_JS.contains("cola.Solver("),
            "big_layout.js must take the positions from d3-force and WebCola"
        );
    }

    #[test]
    fn embedded_app_js_lays_out_a_large_graph_in_slices() {
        assert!(
            APP_JS.contains("DrevoBigLayout.isLargeGraph("),
            "app.js must pick the layout by graph size"
        );
        assert!(
            APP_JS.contains("DrevoBigLayout.createLayout("),
            "app.js must lay a large graph out with big_layout.js"
        );
        assert!(
            APP_JS.contains("DrevoBigLayout.nodeBox("),
            "the layout must be given each node's circle and title box"
        );
        assert!(
            APP_JS.contains("layout.step(1)") && APP_JS.contains("LAYOUT_SLICE_MS"),
            "the layout must be computed in time slices, not in one call"
        );
        assert!(
            INDEX_HTML.contains("id=\"layout-progress\""),
            "the canvas must show the progress of a running layout"
        );
    }

    #[test]
    fn embedded_node_limit_reaches_5000_and_shows_the_value_used() {
        assert!(
            INDEX_HTML.contains("id=\"node-limit\" min=\"1\" max=\"5000\""),
            "the node limit field must allow 5000 nodes"
        );
        assert!(
            GRAPH_MATH_JS.contains("const MAX_NODE_LIMIT = 5000;"),
            "graph_math.js must hold the maximum node limit"
        );
        assert!(
            APP_JS.contains("DrevoGraphMath.clampNodeLimit($nodeLimit.value)")
                && APP_JS.contains("$nodeLimit.value = String(limit)"),
            "app.js must write the limit it uses back into the field"
        );
        assert!(
            !APP_JS.contains("Math.min(n, 2000)"),
            "the limit must not be cut to 2000 in app.js"
        );
    }

    // The Storage panel follows the change stream while it is open (#777):
    // its numbers reload after a change, so there is no Refresh button.
    #[test]
    fn embedded_storage_panel_follows_the_change_stream_instead_of_a_refresh_button() {
        assert!(
            LIVE_REFRESH_JS.contains("createLivePanel"),
            "live_refresh.js must export createLivePanel on DrevoLiveRefresh"
        );
        assert!(
            !INDEX_HTML.contains("id=\"storage-refresh\""),
            "the Storage panel must not need a Refresh button"
        );
        assert!(
            APP_JS.contains("Live.createLivePanel(")
                && APP_JS.contains("storageLive.open(currentDb)")
                && APP_JS.contains("storageLive.close()"),
            "app.js must open the storage stream with the panel and close it with the panel"
        );
    }

    #[test]
    fn embedded_transactions_view_module_is_dom_free_and_loaded_before_app_js() {
        assert!(
            TRANSACTIONS_VIEW_JS.contains("DrevoTransactionsView")
                && TRANSACTIONS_VIEW_JS.contains("terminateRequest"),
            "transactions_view.js must export terminateRequest on DrevoTransactionsView"
        );
        assert!(
            !TRANSACTIONS_VIEW_JS.contains("document") && !TRANSACTIONS_VIEW_JS.contains("window."),
            "transactions_view.js must stay DOM-free so it is unit-testable under node"
        );
        let tv = INDEX_HTML
            .find("/ui/transactions_view.js")
            .expect("index.html must load transactions_view.js");
        let appjs = INDEX_HTML
            .find("/ui/app.js")
            .expect("index.html must load app.js");
        assert!(tv < appjs, "transactions_view.js must load before app.js");
        assert!(
            INDEX_HTML.contains("id=\"storage-transactions\""),
            "the Storage panel must hold the running-transactions list"
        );
        assert!(
            APP_JS.contains("DrevoTransactionsView") && APP_JS.contains("terminateRequest"),
            "app.js must list and terminate transactions through DrevoTransactionsView"
        );
    }

    #[test]
    fn embedded_db_access_module_is_dom_free_and_loaded_before_app_js() {
        assert!(
            DB_ACCESS_JS.contains("DrevoDbAccess") && DB_ACCESS_JS.contains("isReadOnly"),
            "db_access.js must export isReadOnly on DrevoDbAccess"
        );
        assert!(
            !DB_ACCESS_JS.contains("document") && !DB_ACCESS_JS.contains("window."),
            "db_access.js must stay DOM-free so it is unit-testable under node"
        );
        let da = INDEX_HTML
            .find("/ui/db_access.js")
            .expect("index.html must load db_access.js");
        let appjs = INDEX_HTML
            .find("/ui/app.js")
            .expect("index.html must load app.js");
        assert!(da < appjs, "db_access.js must load before app.js");
        assert!(
            APP_JS.contains("DrevoDbAccess") && APP_JS.contains("writeBlockedReason"),
            "app.js must mark read-only databases through DrevoDbAccess"
        );
    }

    #[test]
    fn embedded_backups_view_module_is_dom_free_and_loaded_before_app_js() {
        assert!(
            BACKUPS_VIEW_JS.contains("DrevoBackupsView")
                && BACKUPS_VIEW_JS.contains("backupRequest"),
            "backups_view.js must export backupRequest on DrevoBackupsView"
        );
        assert!(
            !BACKUPS_VIEW_JS.contains("document") && !BACKUPS_VIEW_JS.contains("window."),
            "backups_view.js must stay DOM-free so it is unit-testable under node"
        );
        let bv = INDEX_HTML
            .find("/ui/backups_view.js")
            .expect("index.html must load backups_view.js");
        let appjs = INDEX_HTML
            .find("/ui/app.js")
            .expect("index.html must load app.js");
        assert!(bv < appjs, "backups_view.js must load before app.js");
        assert!(
            INDEX_HTML.contains("id=\"storage-backups\""),
            "the Storage panel must hold the physical backups"
        );
        assert!(
            APP_JS.contains("DrevoBackupsView") && APP_JS.contains("backupRequest"),
            "app.js must take backups through DrevoBackupsView"
        );
    }

    #[test]
    fn embedded_auth_module_is_dom_free_and_loaded_before_app_js() {
        assert!(AUTH_JS.contains("DrevoAuth") && AUTH_JS.contains("authView"));
        assert!(
            !AUTH_JS.contains("document") && !AUTH_JS.contains("window."),
            "auth.js must stay DOM-free so it is unit-testable under node"
        );
        let auth = INDEX_HTML
            .find("/ui/auth.js")
            .expect("index.html must load auth.js");
        let appjs = INDEX_HTML
            .find("/ui/app.js")
            .expect("index.html must load app.js");
        assert!(auth < appjs, "auth.js must load before app.js");
    }

    #[test]
    fn embedded_app_js_calls_existing_http_endpoints() {
        // Lock the contract between the UI and the HTTP API: the JS
        // must speak the same paths as `src/api.rs`.
        assert!(APP_JS.contains("/search/fts"));
        assert!(APP_JS.contains("/nodes/"));
        assert!(APP_JS.contains("/subgraph"));
    }

    #[test]
    fn embedded_app_js_initialises_cytoscape() {
        assert!(APP_JS.contains("cytoscape("));
        assert!(APP_JS.contains("container: document.getElementById(\"cy\")"));
    }

    #[test]
    fn embedded_styles_css_defines_three_column_layout() {
        // The layout class is what makes the results-pane / canvas /
        // inspector triptych work. Lock it from drifting.
        assert!(STYLES_CSS.contains(".layout"));
        assert!(STYLES_CSS.contains("grid-template-columns"));
    }

    // ── Phase 15 task 00093 - Web UI kinetics ────────────────────────────

    #[test]
    fn embedded_index_loads_fcose_layout_extension() {
        // fcose physics layout is a Cytoscape extension; it (and its
        // `cose-base` / `layout-base` deps) must be loaded same-origin
        // after the core library, otherwise `layout: { name: "fcose" }`
        // throws "No such layout `fcose` found".
        assert!(
            INDEX_HTML.contains("/ui/vendor/cytoscape-fcose.js"),
            "index.html must load the vendored cytoscape-fcose extension"
        );
        // fcose depends on cose-base which depends on layout-base - both
        // must be present and ordered before the extension.
        assert!(
            INDEX_HTML.contains("/ui/vendor/cose-base.js")
                && INDEX_HTML.contains("/ui/vendor/layout-base.js"),
            "cytoscape-fcose needs cose-base + layout-base loaded first"
        );
        // Load order matters: core, then layout-base, cose-base, fcose.
        let core = INDEX_HTML.find("/ui/vendor/cytoscape.min.js").unwrap();
        let lb = INDEX_HTML.find("/ui/vendor/layout-base.js").unwrap();
        let cb = INDEX_HTML.find("/ui/vendor/cose-base.js").unwrap();
        let fc = INDEX_HTML.find("/ui/vendor/cytoscape-fcose.js").unwrap();
        assert!(
            core < lb && lb < cb && cb < fc,
            "vendored scripts must load in order: core, layout-base, cose-base, fcose"
        );
    }

    #[test]
    fn embedded_index_has_tooltip_container() {
        // The hover tooltip is a single absolutely-positioned element
        // that app.js moves + fills on `mouseover`.
        assert!(
            INDEX_HTML.contains("id=\"cy-tooltip\""),
            "index.html must contain the #cy-tooltip element app.js drives"
        );
    }

    #[test]
    fn embedded_app_js_uses_fcose_layout() {
        // The graph must lay out with fcose physics, not the old
        // static `concentric` arrangement.
        assert!(
            APP_JS.contains("name: \"fcose\""),
            "app.js must run the fcose layout"
        );
        // The legacy concentric layout must be gone so we don't ship two
        // competing layout calls.
        assert!(
            !APP_JS.contains("concentric"),
            "the placeholder concentric layout must be replaced by fcose"
        );
    }

    #[test]
    fn embedded_app_js_double_click_expands_node() {
        // Double-clicking a node fetches its 1-hop neighbourhood and
        // merges it into the existing graph (incremental expansion),
        // rather than replacing the whole canvas like a result click.
        assert!(
            APP_JS.contains("expandNode"),
            "app.js must define an expandNode handler"
        );
        assert!(
            APP_JS.contains("subgraph?depth=1"),
            "expandNode must request the 1-hop subgraph for incremental growth"
        );
        // Cytoscape core has no native double-tap; a manual detector
        // keyed off a time threshold is the documented pattern.
        assert!(
            APP_JS.contains("DOUBLE_TAP_MS"),
            "app.js must implement double-tap detection via a time threshold"
        );
    }

    #[test]
    fn embedded_app_js_edge_tap_opens_inspector() {
        // Clicking a relationship on the canvas must populate the right
        // sidebar with the edge's metadata (kind, endpoints, properties) -
        // not just hover-highlight it. A dedicated `tap` handler on the
        // `edge` selector routes the edge's raw wire object to the
        // inspector.
        assert!(
            APP_JS.contains("\"tap\", \"edge\""),
            "app.js must wire a tap handler on the edge selector"
        );
        assert!(
            APP_JS.contains("renderEdgeInspector"),
            "app.js must render edge metadata in the inspector"
        );
        // The edge inspector must surface the endpoints so the panel is
        // meaningful for a relationship (a node inspector never shows
        // from_id/to_id).
        assert!(
            APP_JS.contains("from_id") && APP_JS.contains("to_id"),
            "edge inspector must show the source/target endpoints"
        );
    }

    #[test]
    fn embedded_app_js_colors_nodes_dynamically() {
        // Node colour is derived from `kind` for *any* kind, not just
        // the three hard-coded selectors - a hash-to-hue function gives
        // every distinct kind a stable, distinguishable colour.
        assert!(
            APP_JS.contains("colorForKind"),
            "app.js must derive node colour dynamically from kind"
        );
    }

    #[test]
    fn embedded_app_js_shows_tooltips() {
        // Hovering a node reveals a tooltip; leaving hides it.
        assert!(
            APP_JS.contains("mouseover") && APP_JS.contains("mouseout"),
            "app.js must wire mouseover/mouseout tooltip handlers"
        );
        assert!(
            APP_JS.contains("cy-tooltip"),
            "app.js must drive the #cy-tooltip element"
        );
    }

    #[test]
    fn embedded_styles_css_styles_tooltip() {
        assert!(
            STYLES_CSS.contains("#cy-tooltip"),
            "styles.css must style the #cy-tooltip element"
        );
    }

    // ── Graph overview on load (Neo4j-Browser-style initial view) ────────

    #[test]
    fn embedded_index_has_overview_controls() {
        // A configurable node-count input (Neo4j's "Initial Node Display
        // Limit") and a container for the per-kind chips must exist in the
        // HTML for app.js to drive.
        assert!(
            INDEX_HTML.contains("id=\"node-limit\""),
            "index.html must contain the #node-limit control (configurable sample size)"
        );
        assert!(
            INDEX_HTML.contains("id=\"kind-chips\""),
            "index.html must contain the #kind-chips container for label chips"
        );
    }

    #[test]
    fn embedded_app_js_renders_overview_on_load() {
        // On load the canvas must auto-render a bounded sample of the graph
        // (not sit empty), fetched once from /export/overview and cached:
        // what the overview draws, not the whole dump with its embeddings
        // (#846).
        assert!(
            APP_JS.contains("apiGet(\"/export/overview\")"),
            "app.js must fetch the overview from /export/overview"
        );
        assert!(
            !APP_JS.contains("apiGet(\"/export/json\")"),
            "app.js must not download the whole graph dump"
        );
        assert!(
            APP_JS.contains("loadFullNode(") && APP_JS.contains("apiGet(`/nodes/${"),
            "the inspector must fetch a node's full properties when it is opened"
        );
        assert!(
            APP_JS.contains("loadOverview"),
            "app.js must define a loadOverview() entry point"
        );
        // The overview must actually run at bootstrap, alongside the
        // existing cytoscape init / server-info calls.
        assert!(
            APP_JS.matches("loadOverview(").count() >= 2,
            "app.js must call loadOverview() at startup (definition + invocation)"
        );
    }

    #[test]
    fn embedded_app_js_sample_is_configurable_and_kind_filtered() {
        // The sample size is read from the #node-limit control (configurable
        // like Neo4j), and clicking a kind chip re-renders that kind.
        assert!(
            APP_JS.contains("node-limit"),
            "app.js must read the configurable sample size from #node-limit"
        );
        assert!(
            APP_JS.contains("renderSample"),
            "app.js must define renderSample() to draw a bounded node set"
        );
        assert!(
            APP_JS.contains("kind-chips") || APP_JS.contains("renderKindChips"),
            "app.js must build the per-kind chips"
        );
    }

    #[test]
    fn embedded_app_js_induced_edges_only() {
        // A sample of N nodes must draw only edges whose BOTH endpoints are
        // in the sampled set - otherwise cytoscape throws on a dangling
        // edge endpoint. Lock the membership-filter helper.
        assert!(
            APP_JS.contains("inducedEdges") || APP_JS.contains("has(e.from_id)"),
            "app.js must keep only induced edges (both endpoints in the sample)"
        );
    }

    #[test]
    fn embedded_styles_css_styles_kind_chips() {
        assert!(
            STYLES_CSS.contains(".kind-chip"),
            "styles.css must style the .kind-chip elements"
        );
    }

    // ── Light / dark theme ───────────────────────────────────────────────

    #[test]
    fn embedded_index_defaults_to_dark_theme_with_toggle() {
        assert!(
            INDEX_HTML.contains("data-theme=\"dark\""),
            "default theme must be dark"
        );
        assert!(
            INDEX_HTML.contains("id=\"theme-toggle\""),
            "the topbar must carry a #theme-toggle control"
        );
    }

    #[test]
    fn embedded_styles_css_defines_both_themes() {
        // Dark is the default `:root` palette; light overrides via the
        // `[data-theme="light"]` selector. Both must be present.
        assert!(
            STYLES_CSS.contains("html[data-theme=\"light\"]")
                || STYLES_CSS.contains("[data-theme=\"light\"]"),
            "styles.css must define a light-theme override block"
        );
        assert!(
            STYLES_CSS.contains("--radius"),
            "styles.css must use the modern radius variable (rounded UI)"
        );
    }

    #[test]
    fn embedded_app_js_toggles_theme_and_reskins_canvas() {
        assert!(
            APP_JS.contains("applyTheme") && APP_JS.contains("data-theme"),
            "app.js must toggle the document data-theme"
        );
        assert!(
            APP_JS.contains("cyStyle"),
            "app.js must re-skin the Cytoscape canvas per theme"
        );
        assert!(
            APP_JS.contains("drevo-theme"),
            "app.js must persist the chosen theme"
        );
    }

    #[test]
    fn embedded_app_js_declutters_the_graph() {
        // The cramped look came from relationship captions everywhere + node
        // labels piling over edges. Captions are hidden by default and shown
        // on hover; node labels carry a halo so they stay legible.
        assert!(
            APP_JS.contains("\"text-opacity\": 0"),
            "edge captions must be hidden by default"
        );
        assert!(
            APP_JS.contains("edge.hl") || APP_JS.contains("addClass(\"hl\")"),
            "edge captions must be revealed on hover/selection"
        );
        assert!(
            APP_JS.contains("text-outline-width"),
            "node labels must have a halo so they read over edges/other nodes"
        );
    }

    // ── Cypher query bar (Neo4j-Browser-style) ───────────────────────────

    #[test]
    fn embedded_app_js_runs_cypher_queries() {
        // The top bar must accept Cypher (not only FTS) and POST it to the
        // /cypher endpoint, auto-detecting which mode the input is.
        assert!(
            APP_JS.contains("/cypher"),
            "app.js must POST to the /cypher endpoint"
        );
        assert!(
            APP_JS.contains("runCypher"),
            "app.js must define runCypher()"
        );
        assert!(
            APP_JS.contains("looksLikeCypher"),
            "app.js must auto-detect Cypher vs FTS input"
        );
        // The graph projection returned by /cypher must reach the canvas.
        assert!(
            APP_JS.contains(".graph"),
            "app.js must render the /cypher graph projection"
        );
        // "Connect result nodes" (Neo4j Browser parity): a node-only result
        // must still be wired with the edges that exist between the returned
        // nodes, so `MATCH (n) RETURN n` is not a disconnected grid.
        assert!(
            APP_JS.contains("connectResultNodes"),
            "app.js must connect result nodes with their inter-node edges"
        );
    }
}
