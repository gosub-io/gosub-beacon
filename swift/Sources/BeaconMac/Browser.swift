import AppKit
import CBeacon
import Foundation

/// A window showing some of a browser's tabs.
protocol BrowserListener: AnyObject {
    func owns(_ tab: BeaconTabId) -> Bool
    func handle(_ events: [Browser.Event])
}

/// Swift's view of the browser. A thin wrapper over the C ABI that turns pointers into
/// values and nothing else.
///
/// Deliberately holds no state of its own — no tab array, no current URL. Everything is
/// asked for when needed. That is the discipline the ABI is built around: two lists that
/// can disagree is the bug this architecture exists to avoid, and the shell is where it
/// would creep back in.
final class Browser {
    private let handle: OpaquePointer

    init?(profileDirectory: String? = nil, private isPrivate: Bool = false) {
        // The config's string must outlive the call, hence the explicit scope.
        var created: OpaquePointer?
        if let dir = profileDirectory {
            dir.withCString { cdir in
                var config = BeaconConfig(user_data_dir: cdir, private_mode: isPrivate)
                created = beacon_new(&config)
            }
        } else {
            var config = BeaconConfig(user_data_dir: nil, private_mode: isPrivate)
            created = beacon_new(&config)
        }
        guard let created else { return nil }
        handle = created
        // Every window shows it: see DnsQuestionStrip.
        beacon_enable_dns_question(handle)
    }

    deinit {
        pump?.invalidate()
        beacon_free(handle)
    }

    /// Why a browser would not start: a sentence for the user, what they can do about it
    /// when there is something, and the error underneath.
    struct Failure {
        let reason: String
        let hint: String?
        let detail: String
    }

    /// Why the last `init` returned nil. nil after one that worked.
    static func lastFailure() -> Failure? {
        guard let reason = ownedString(beacon_last_error()) else { return nil }
        return Failure(
            reason: reason,
            hint: ownedString(beacon_last_error_hint()),
            detail: ownedString(beacon_last_error_detail()) ?? ""
        )
    }

    private static func ownedString(_ pointer: UnsafeMutablePointer<CChar>?) -> String? {
        guard let pointer else { return nil }
        defer { beacon_string_free(pointer) }
        return String(cString: pointer)
    }

    /// A private session: cookies and storage in memory only, no visited history recorded.
    /// Bookmarks and settings remain the shared persistent ones.
    var isPrivate: Bool { beacon_is_private(handle) }

    // ── tabs ──────────────────────────────────────────────────────────────

    @discardableResult
    func openTab(_ url: String) -> BeaconTabId {
        url.withCString { beacon_open_tab(handle, $0) }
    }

    /// Open a tab immediately after another, which is what "New Tab to the Right" and
    /// "Duplicate Tab" mean: a tab opened from another belongs beside it, not behind
    /// everything opened since.
    @discardableResult
    func openTab(_ url: String, after: BeaconTabId) -> BeaconTabId {
        url.withCString { beacon_open_tab_after(handle, $0, after) }
    }

    func closeTab(_ tab: BeaconTabId) { beacon_close_tab(handle, tab) }
    func activateTab(_ tab: BeaconTabId) { beacon_activate_tab(handle, tab) }

    /// Bring back the most recently closed tab. 0 when there is nothing to reopen.
    @discardableResult
    func reopenClosedTab() -> BeaconTabId { beacon_reopen_closed_tab(handle) }

    func isPinned(_ tab: BeaconTabId) -> Bool { beacon_tab_is_pinned(handle, tab) }
    func setPinned(_ tab: BeaconTabId, _ pinned: Bool) { beacon_set_tab_pinned(handle, tab, pinned) }
    func moveTab(_ tab: BeaconTabId, to index: Int) { beacon_move_tab(handle, tab, index) }

    var tabCount: Int { beacon_tab_count(handle) }
    var activeTab: BeaconTabId { beacon_active_tab(handle) }
    func tab(at index: Int) -> BeaconTabId { beacon_tab_at(handle, index) }

    /// Every open tab, in strip order. Asked for fresh each time the strip is rebuilt.
    var tabs: [BeaconTabId] { (0..<tabCount).map { tab(at: $0) } }

    func title(of tab: BeaconTabId) -> String { takeString(beacon_tab_title(handle, tab)) }
    func url(of tab: BeaconTabId) -> String { takeString(beacon_tab_url(handle, tab)) }
    func isLoading(_ tab: BeaconTabId) -> Bool { beacon_tab_is_loading(handle, tab) }
    func canGoBack(_ tab: BeaconTabId) -> Bool { beacon_tab_can_go_back(handle, tab) }
    func canGoForward(_ tab: BeaconTabId) -> Bool { beacon_tab_can_go_forward(handle, tab) }

    /// 0...1, or nil when nothing is loading or the server never sent a length. nil means
    /// an indeterminate indicator, not an empty bar.
    func progress(of tab: BeaconTabId) -> Double? {
        let value = beacon_tab_progress(handle, tab)
        return value < 0 ? nil : value
    }

    /// The favicon, decoded. The ABI lends the bytes only until the next call, so this
    /// copies them into an NSImage immediately and never holds the pointer.
    func favicon(of tab: BeaconTabId) -> NSImage? {
        var length = 0
        guard let bytes = beacon_tab_favicon(handle, tab, &length), length > 0 else { return nil }
        let data = Data(bytes: bytes, count: length)
        return NSImage(data: data)
    }

    // ── commands ──────────────────────────────────────────────────────────

    func navigate(_ tab: BeaconTabId, to url: String) {
        url.withCString { beacon_navigate(handle, tab, $0) }
    }

    /// What to load for `text` typed into the address bar: a search for words, the address
    /// otherwise. Not for bookmarks or links.
    func resolveTyped(_ text: String) -> String {
        text.withCString { takeString(beacon_resolve_typed(handle, $0)) }
    }

    func back() { beacon_back(handle) }
    func forward() { beacon_forward(handle) }
    func reload(ignoringCache: Bool = false) { beacon_reload(handle, ignoringCache) }
    func stop() { beacon_stop(handle) }

    // ── input ─────────────────────────────────────────────────────────────

    /// Page area in CSS pixels, and device pixels per CSS pixel. The scale is what keeps
    /// text sharp on a Retina display.
    func setViewport(_ tab: BeaconTabId, width: UInt32, height: UInt32, scale: Float) {
        beacon_set_viewport(handle, tab, width, height, scale)
    }

    func mouseMoved(_ tab: BeaconTabId, x: Float, y: Float) { beacon_mouse_move(handle, tab, x, y) }
    func mouseDown(_ tab: BeaconTabId, x: Float, y: Float, button: BeaconButton = BEACON_BUTTON_LEFT) {
        beacon_mouse_down(handle, tab, x, y, button)
    }
    func mouseUp(_ tab: BeaconTabId, x: Float, y: Float, button: BeaconButton = BEACON_BUTTON_LEFT) {
        beacon_mouse_up(handle, tab, x, y, button)
    }
    func scroll(_ tab: BeaconTabId, dx: Float, dy: Float, precise: Bool) {
        beacon_scroll(handle, tab, dx, dy, precise)
    }

    // ── keyboard ──────────────────────────────────────────────────────────

    func keyDown(_ tab: BeaconTabId, key: String, code: String?, modifiers: UInt32) {
        key.withCString { k in
            if let code {
                code.withCString { c in beacon_key_down(handle, tab, k, c, modifiers) }
            } else {
                beacon_key_down(handle, tab, k, nil, modifiers)
            }
        }
    }

    func keyUp(_ tab: BeaconTabId, key: String, code: String?, modifiers: UInt32) {
        key.withCString { k in
            if let code {
                code.withCString { c in beacon_key_up(handle, tab, k, c, modifiers) }
            } else {
                beacon_key_up(handle, tab, k, nil, modifiers)
            }
        }
    }

    /// Committed text from the input method — the only correct route for dead keys, CJK
    /// and emoji. Never synthesised from key names.
    func textInput(_ tab: BeaconTabId, text: String) {
        text.withCString { beacon_text_input(handle, tab, $0) }
    }

    // ── zoom ──────────────────────────────────────────────────────────────

    /// The ladder mainstream browsers step through, so Cmd+= lands on familiar numbers.
    static let zoomLevels: [Float] = [0.25, 0.33, 0.5, 0.67, 0.75, 0.9, 1.0, 1.1, 1.25, 1.5, 1.75, 2.0, 2.5, 3.0, 4.0, 5.0]

    func zoom(of tab: BeaconTabId) -> Float { beacon_zoom(handle, tab) }
    func setZoom(_ tab: BeaconTabId, _ zoom: Float) { beacon_set_zoom(handle, tab, zoom) }

    /// Step one notch up (+1) or down (-1) the ladder.
    func stepZoom(_ tab: BeaconTabId, by direction: Int) {
        let current = zoom(of: tab)
        let index = Self.zoomLevels.firstIndex { abs($0 - current) < 0.001 } ?? 6
        let next = min(max(index + direction, 0), Self.zoomLevels.count - 1)
        setZoom(tab, Self.zoomLevels[next])
    }

    // ── bookmarks ─────────────────────────────────────────────────────────

    func isBookmarked(_ tab: BeaconTabId) -> Bool { beacon_tab_is_bookmarked(handle, tab) }
    @discardableResult
    func toggleBookmark(_ tab: BeaconTabId) -> Bool { beacon_toggle_bookmark(handle, tab) }

    struct Bookmark {
        let url: String
        let title: String
    }

    var bookmarks: [Bookmark] {
        (0..<beacon_bookmark_count(handle)).map { index in
            Bookmark(
                url: takeString(beacon_bookmark_url(handle, index)),
                title: takeString(beacon_bookmark_title(handle, index))
            )
        }
    }

    // ── history ───────────────────────────────────────────────────────────

    struct VisitedPage {
        let url: String
        let title: String
        let visitCount: UInt64
    }

    /// Forget every visited page; bookmarks stay.
    func clearHistory() { beacon_clear_history(handle) }
    /// Forget every cookie, on disk too.
    func clearCookies() { beacon_clear_cookies(handle) }

    /// Visited pages matching `query`, best first. An empty query matches nothing — a
    /// suggestion list for "" would be a history browser, not an autocomplete.

    func searchHistory(_ query: String, limit: Int = 8) -> [VisitedPage] {
        let count = query.withCString { beacon_history_search(handle, $0, limit) }
        return (0..<count).map { index in
            VisitedPage(
                url: takeString(beacon_history_url(handle, index)),
                title: takeString(beacon_history_title(handle, index)),
                visitCount: beacon_history_visit_count(handle, index)
            )
        }
    }

    // ── developer panel ───────────────────────────────────────────────────

    struct LogLine {
        let level: UInt32
        let target: String
        let message: String
        /// Milliseconds since the epoch. Stored rather than formatted, because how a
        /// timestamp should look is this shell's business and its locale's.
        let timestampMs: UInt64

        var levelName: String {
            switch level {
            case BEACON_LOG_ERROR: return "ERROR"
            case BEACON_LOG_WARN: return "WARN"
            case BEACON_LOG_INFO: return "INFO"
            case BEACON_LOG_DEBUG: return "DEBUG"
            default: return "TRACE"
            }
        }
    }

    /// The newest `max` log records. What is captured depends on `BEACON_LOG`/`RUST_LOG`,
    /// which default to warnings only.
    func logSnapshot(max: Int = 1000) -> [LogLine] {
        let count = beacon_log_snapshot(handle, max)
        return (0..<count).map { index in
            LogLine(
                level: beacon_log_level(handle, index),
                target: takeString(beacon_log_target(handle, index)),
                message: takeString(beacon_log_message(handle, index)),
                timestampMs: beacon_log_timestamp(handle, index)
            )
        }
    }

    func clearLogs() { beacon_log_clear(handle) }

    struct Timing {
        let namespace: String
        /// What the namespace measures, from the engine's own table. nil for one it does
        /// not know — a caller timed it by hand — rather than the name repeated back.
        let describes: String?
        let count: UInt64
        let totalUs: UInt64
        let minUs: UInt64
        let maxUs: UInt64
        let avgUs: UInt64
        let p50Us: UInt64
        let p95Us: UInt64
        let p99Us: UInt64
    }

    /// The engine's timing table, slowest namespace first. Empty when the engine was built
    /// without its `timing` feature.
    func timings() -> [Timing] {
        let count = beacon_timing_snapshot(handle)
        return (0..<count).compactMap { index in
            var row = BeaconTiming()
            guard beacon_timing_at(handle, index, &row) else { return nil }
            return Timing(
                namespace: takeString(beacon_timing_namespace(handle, index)),
                describes: optionalString(beacon_timing_describes(handle, index)),
                count: row.count,
                totalUs: row.total_us,
                minUs: row.min_us,
                maxUs: row.max_us,
                avgUs: row.avg_us,
                p50Us: row.p50_us,
                p95Us: row.p95_us,
                p99Us: row.p99_us
            )
        }
    }

    func resetTimings() { beacon_timing_reset(handle) }

    // ── the network panel ─────────────────────────────────────────────────

    /// One request, copied out of the ABI's snapshot.
    ///
    /// A value rather than an index wrapper because the panel refreshes four times a
    /// second and the snapshot underneath is replaced each time; a row the table is part
    /// way through drawing must not be able to change identity. The body is the exception
    /// — it can be megabytes, and only the selected row ever needs it — so that stays
    /// behind `bodyText(at:)`, valid until the next snapshot.
    struct Request {
        let index: Int
        let url: String
        let kind: String
        let initiator: String
        let method: String?
        let contentType: String?
        let error: String?
        let stateLabel: String
        let phaseLabel: String
        let phaseHint: String
        /// Why there is no DNS or connect time: a reused connection, a cache hit, a local
        /// scheme, or nothing reported. nil when the request opened a connection.
        let connectionNote: String?
        let failureLabel: String?
        let failureHint: String?
        let requestHeaders: [(String, String)]
        let responseHeaders: [(String, String)]
        let redirects: [(UInt32, String)]

        let startedMs: UInt64
        let receivedBytes: UInt64
        /// What the server said it would send, which is not always what arrived.
        let contentLength: UInt64?
        /// nil while the request is still in flight.
        let elapsedUs: UInt64?
        /// nil when nothing was resolved; see `connectionNote`.
        let dnsUs: UInt64?
        let connectUs: UInt64?
        /// When the response headers landed, on the same clock as `startedMs`. The split
        /// between waiting for the server and reading the body.
        let headersMs: UInt64?
        let status: UInt32?
        let state: BeaconRequestState
        let phase: BeaconRequestPhase
        let hasBody: Bool
        let bodyTruncated: Bool
        /// A body was captured and then dropped to stay inside the budget — worth saying,
        /// because it is not the same as never having captured one.
        let bodyEvicted: Bool

        var isInFlight: Bool { phase != BEACON_PHASE_DONE }
    }

    /// Copy the requests for `tab`, or every tab when it is 0.
    func networkSnapshot(tab: BeaconTabId = 0) -> [Request] {
        let count = beacon_net_snapshot(handle, tab)
        return (0..<count).compactMap { index in
            var row = BeaconRequest()
            guard beacon_net_at(handle, index, &row) else { return nil }
            return Request(
                index: index,
                url: takeString(beacon_net_url(handle, index)),
                kind: takeString(beacon_net_kind(handle, index)),
                initiator: takeString(beacon_net_initiator(handle, index)),
                method: optionalString(beacon_net_method(handle, index)),
                contentType: optionalString(beacon_net_content_type(handle, index)),
                error: optionalString(beacon_net_error(handle, index)),
                stateLabel: takeString(beacon_net_state_label(handle, index)),
                phaseLabel: takeString(beacon_net_phase_label(handle, index)),
                phaseHint: takeString(beacon_net_phase_hint(handle, index)),
                connectionNote: optionalString(beacon_net_connection_note(handle, index)),
                failureLabel: optionalString(beacon_net_failure_label(handle, index)),
                failureHint: optionalString(beacon_net_failure_hint(handle, index)),
                requestHeaders: (0..<row.request_header_count).map { i in
                    (
                        takeString(beacon_net_request_header_name(handle, index, i)),
                        takeString(beacon_net_request_header_value(handle, index, i))
                    )
                },
                responseHeaders: (0..<row.response_header_count).map { i in
                    (
                        takeString(beacon_net_response_header_name(handle, index, i)),
                        takeString(beacon_net_response_header_value(handle, index, i))
                    )
                },
                redirects: (0..<row.redirect_count).map { i in
                    (beacon_net_redirect_status(handle, index, i), takeString(beacon_net_redirect_url(handle, index, i)))
                },
                startedMs: row.started_ms,
                receivedBytes: row.received_bytes,
                contentLength: present(row.content_length),
                elapsedUs: present(row.elapsed_us),
                dnsUs: present(row.dns_us),
                connectUs: present(row.connect_us),
                headersMs: present(row.headers_ms),
                status: row.status == 0 ? nil : row.status,
                state: row.state,
                phase: row.phase,
                hasBody: row.has_body,
                bodyTruncated: row.body_truncated,
                bodyEvicted: row.body_evicted
            )
        }
    }

    /// The captured body of the row at `index` of the last snapshot, decoded for display.
    func bodyText(at index: Int) -> String? {
        optionalString(beacon_net_body_text(handle, index))
    }

    func clearRequests() { beacon_net_clear(handle) }

    /// Copy response bodies, and show the header values the engine redacts by default.
    /// Both follow the panel's visibility: a panel nobody has open has no business holding
    /// page bodies or copying credentials into memory.
    func setInspecting(_ inspecting: Bool) {
        beacon_net_set_capture_bodies(handle, inspecting)
        beacon_net_set_show_sensitive_headers(handle, inspecting)
    }

    var capturedBodyBytes: Int { beacon_net_captured_body_bytes(handle) }

    // ── settings ──────────────────────────────────────────────────────────

    struct SettingRow {
        let key: String
        let description: String
        let value: String
        let defaultValue: String
        let type: BeaconSettingType
        let isModified: Bool
        /// The literal values this setting accepts, when it is restricted to some. A
        /// non-empty list means a popup rather than a text field.
        let choices: [String]
        /// The bounds of a numeric setting, when the schema gives any.
        let bounds: (Int64, Int64)?
        /// Why the setting does nothing now: the chosen DNS mode does not use it.
        let unused: String?
        /// The DNS providers to pick from here. Empty for every setting but the DNS mode.
        let providers: [DnsProvider]
        /// Whether DNS asks a server that is no provider's. Said above `providers`.
        let serverIsCustom: Bool
    }

    struct DnsProvider {
        let index: Int
        let name: String
        let about: String
        let privacyPolicy: String
        let isUsed: Bool
    }

    /// Settings whose key matches `filter`, sorted. An empty filter is everything.
    func settings(matching filter: String = "") -> [SettingRow] {
        let count = filter.withCString { beacon_settings_snapshot(handle, $0) }
        let serverIsCustom = beacon_dns_server_is_custom(handle)
        return (0..<count).map { index in
            var low: Int64 = 0
            var high: Int64 = 0
            let bounded = beacon_setting_range(handle, index, &low, &high)
            return SettingRow(
                key: takeString(beacon_setting_key(handle, index)),
                description: takeString(beacon_setting_description(handle, index)),
                value: takeString(beacon_setting_value(handle, index)),
                defaultValue: takeString(beacon_setting_default(handle, index)),
                type: beacon_setting_type(handle, index),
                isModified: beacon_setting_is_modified(handle, index),
                choices: (0..<beacon_setting_choice_count(handle, index)).map { choice in
                    takeString(beacon_setting_choice(handle, index, choice))
                },
                bounds: bounded ? (low, high) : nil,
                unused: optionalString(beacon_setting_unused(handle, index)),
                providers: (0..<beacon_setting_provider_count(handle, index)).map { provider in
                    DnsProvider(
                        index: provider,
                        name: takeString(beacon_dns_provider_name(handle, provider)),
                        about: takeString(beacon_dns_provider_about(handle, provider)),
                        privacyPolicy: takeString(beacon_dns_provider_privacy_policy(handle, provider)),
                        isUsed: beacon_dns_provider_is_used(handle, provider)
                    )
                },
                serverIsCustom: serverIsCustom
            )
        }
    }

    /// Write a setting, typed by its own schema. False when the store refused it — put the
    /// editor back rather than assume it landed.
    @discardableResult
    func setSetting(_ key: String, to value: String) -> Bool {
        key.withCString { k in value.withCString { v in beacon_setting_set(handle, k, v) } }
    }

    @discardableResult
    func resetSetting(_ key: String) -> Bool {
        key.withCString { beacon_setting_reset(handle, $0) }
    }

    /// What the engine says is wrong with `text` as the value of `key`, to show while it is
    /// typed. nil when it finds nothing.
    func settingProblem(_ key: String, _ text: String) -> String? {
        key.withCString { k in text.withCString { t in optionalString(beacon_setting_problem(handle, k, t)) } }
    }

    /// Point DNS at a provider. False when the store refused it.
    func useDnsProvider(_ index: Int) -> Bool { beacon_dns_provider_use(handle, index) }

    // ── the DNS question ──────────────────────────────────────────────────

    /// What the user is asked before a name goes to the system's DNS.
    struct DnsQuestion {
        let id: UInt64
        let heading: String
        let text: String
        /// The server's certificate was rejected: to be shown as a warning.
        let isWarning: Bool
    }

    /// The question that is out. One for the whole browser, so every window shows it.
    var dnsQuestion: DnsQuestion? {
        let id = beacon_dns_question(handle)
        guard id != 0 else { return nil }
        return DnsQuestion(
            id: id,
            heading: takeString(beacon_dns_question_heading(handle)),
            text: takeString(beacon_dns_question_text(handle)),
            isWarning: beacon_dns_question_is_warning(handle)
        )
    }

    /// What the button for `choice` says; for closing, its tooltip.
    func dnsChoiceLabel(_ choice: BeaconDnsChoice) -> String { takeString(beacon_dns_choice_label(handle, choice)) }

    /// False when it was not taken: the question is no longer out, or an allow came too soon
    /// after it to be meant for it.
    @discardableResult
    func answerDnsQuestion(_ id: UInt64, _ choice: BeaconDnsChoice) -> Bool {
        beacon_dns_question_answer(handle, id, choice)
    }

    /// One setting's current value, or nil when the engine has no such key.
    func setting(_ key: String) -> String? {
        settings(matching: key).first { $0.key == key }?.value
    }

    /// The page a new tab opens on. Asked for rather than hard-coded, so the setting means
    /// the same thing here as it does in the GTK shell.
    var homepage: String { takeString(beacon_homepage(handle)) }

    // ── what is under the pointer ─────────────────────────────────────────

    /// What is at a page point. Answered asynchronously: the token comes back now and a
    /// `BEACON_HIT_TEST` event carrying it arrives later.
    func hitTest(_ tab: BeaconTabId, x: Float, y: Float) -> UInt64 {
        beacon_hit_test(handle, tab, x, y)
    }

    /// The last hit-test answer.
    struct Hit {
        let link: String?
        let image: String?
        let text: String?
        let selection: String?
        let isEditable: Bool

        var isEmpty: Bool { link == nil && image == nil && text == nil && selection == nil }
    }

    var lastHit: Hit {
        Hit(
            link: optionalString(beacon_hit_link(handle)),
            image: optionalString(beacon_hit_image(handle)),
            text: optionalString(beacon_hit_text(handle)),
            selection: optionalString(beacon_hit_selection(handle)),
            isEditable: beacon_hit_is_editable(handle)
        )
    }

    // ── pickers ───────────────────────────────────────────────────────────

    /// Which picker a `BEACON_PICKER` event asks for, from its `number`.
    enum PickerKind {
        case color, date, time, dateTimeLocal, month, week

        init?(number: Double) {
            switch UInt32(number) {
            case BEACON_PICKER_COLOR.rawValue: self = .color
            case BEACON_PICKER_DATE.rawValue: self = .date
            case BEACON_PICKER_TIME.rawValue: self = .time
            case BEACON_PICKER_DATETIME_LOCAL.rawValue: self = .dateTimeLocal
            case BEACON_PICKER_MONTH.rawValue: self = .month
            case BEACON_PICKER_WEEK.rawValue: self = .week
            default: return nil
            }
        }
    }

    /// Where the control that asked for a picker is, in unzoomed CSS px of the page view,
    /// from the last `BEACON_PICKER` event. nil when none has asked.
    func pickerAnchor() -> CGRect? {
        var rect = BeaconRect()
        guard beacon_picker_anchor(handle, &rect) else { return nil }
        return CGRect(x: CGFloat(rect.x), y: CGFloat(rect.y), width: CGFloat(rect.width), height: CGFloat(rect.height))
    }

    /// The control's `min`, `max` and `step` as written, from the last `BEACON_PICKER` event.
    func pickerBounds() -> (min: String?, max: String?, step: String?) {
        (optionalString(beacon_picker_min(handle)), optionalString(beacon_picker_max(handle)), optionalString(beacon_picker_step(handle)))
    }

    /// The picker's current value: a CSS colour in any notation, or the ISO form of a date
    /// kind. Sent on every change, so the control on the page follows the picker.
    func setPickerValue(_ tab: BeaconTabId, _ value: String) {
        value.withCString { beacon_picker_set(handle, tab, $0) }
    }

    /// The picker went away; the engine stops listening until the next request.
    func closePicker(_ tab: BeaconTabId) { beacon_picker_close(handle, tab) }

    // ── source, crashes, forward history, session ─────────────────────────

    /// Open the source of `tab` in a new tab. 0 if it could not be opened.
    @discardableResult
    func viewSource(of tab: BeaconTabId, raw: Bool = false) -> BeaconTabId {
        beacon_view_source(handle, tab, raw)
    }

    /// Why the tab's engine worker died, or nil while it is healthy.
    func crashReason(_ tab: BeaconTabId) -> String? {
        optionalString(beacon_tab_crash_reason(handle, tab))
    }

    /// Give a crashed tab a new worker and reload it, keeping its place and its address.
    @discardableResult
    func reviveTab(_ tab: BeaconTabId) -> Bool { beacon_revive_tab(handle, tab) }

    /// Where forward leads. Usually one entry; more than one means the history forked, and
    /// a press-and-hold on Forward should offer the choice.
    func forwardEntries(_ tab: BeaconTabId) -> [String] {
        let count = beacon_forward_snapshot(handle, tab)
        return (0..<count).map { takeString(beacon_forward_url(handle, $0)) }
    }

    func goForward(to index: Int) { beacon_forward_go(handle, index) }

    struct SessionTab {
        let url: String
        let pinned: Bool
        let active: Bool
    }

    /// The tabs the last session had open. Written as the browser runs, so there is
    /// nothing to save on the way out.
    func previousSession() -> [SessionTab] {
        let count = beacon_session_snapshot(handle)
        return (0..<count).map { index in
            SessionTab(
                url: takeString(beacon_session_url(handle, index)),
                pinned: beacon_session_pinned(handle, index),
                active: beacon_session_active(handle, index)
            )
        }
    }

    // ── downloads ─────────────────────────────────────────────────────────

    struct Download {
        let id: UInt64
        let filename: String
        let path: String
        let progress: Double?
        let received: UInt64
        let state: BeaconDownloadState
    }

    var downloads: [Download] {
        (0..<beacon_download_count(handle)).compactMap { index in
            let id = beacon_download_at(handle, index)
            guard id != 0 else { return nil }
            let fraction = beacon_download_progress(handle, id)
            return Download(
                id: id,
                filename: takeString(beacon_download_filename(handle, id)),
                path: takeString(beacon_download_path(handle, id)),
                progress: fraction < 0 ? nil : fraction,
                received: beacon_download_received(handle, id),
                state: beacon_download_state(handle, id)
            )
        }
    }

    func downloadOfferURL(_ offer: UInt64) -> String {
        takeString(beacon_download_offer_url(handle, offer))
    }

    @discardableResult
    func acceptDownload(_ offer: UInt64, to path: String) -> UInt64 {
        path.withCString { beacon_download_accept(handle, offer, $0) }
    }

    func rejectDownload(_ offer: UInt64) { beacon_download_reject(handle, offer) }

    /// Fetch `url` straight to `path`, the page never loading it.
    @discardableResult
    func download(_ url: String, from tab: BeaconTabId, to path: String) -> UInt64 {
        url.withCString { curl in path.withCString { beacon_download_url(handle, tab, curl, $0) } }
    }
    func openDownload(_ id: UInt64) { beacon_download_open(handle, id) }

    // ── the page, drawn into a view we own ────────────────────────────────

    /// Hand Beacon an NSView to render into. Sizes are device pixels.
    @discardableResult
    func attach(_ tab: BeaconTabId, to view: UnsafeMutableRawPointer, width: UInt32, height: UInt32) -> Bool {
        beacon_attach_view(handle, tab, view, width, height)
    }

    func detach(_ tab: BeaconTabId) { beacon_detach_view(handle, tab) }
    func resizeView(_ tab: BeaconTabId, width: UInt32, height: UInt32) { beacon_resize_view(handle, tab, width, height) }

    @discardableResult
    func draw(_ tab: BeaconTabId) -> Bool { beacon_draw_view(handle, tab) }

    // ── events ────────────────────────────────────────────────────────────

    /// Weak, so a closed window drops out without saying so.
    private struct WeakListener {
        weak var listener: BrowserListener?
    }

    private var listeners: [WeakListener] = []
    private var pump: Timer?

    /// Every window of this browser shares one queue, so one pump drains it and hands each
    /// window the events for its own tabs. A pump per window lost whatever the other took.
    func addListener(_ listener: BrowserListener) {
        listeners.append(WeakListener(listener: listener))
        guard pump == nil else { return }
        // On the main run loop, which keeps every ABI call on the thread AppKit requires.
        let timer = Timer(timeInterval: 1.0 / 60.0, repeats: true) { [weak self] _ in
            self?.dispatchEvents()
        }
        RunLoop.main.add(timer, forMode: .common)
        pump = timer
    }

    func removeListener(_ listener: BrowserListener) {
        listeners.removeAll { $0.listener == nil || $0.listener === listener }
        // No window left to hand events to; the next one starts the pump again.
        if listeners.isEmpty {
            pump?.invalidate()
            pump = nil
        }
    }

    private func dispatchEvents() {
        listeners.removeAll { $0.listener == nil }
        let live = listeners.compactMap(\.listener)
        guard !live.isEmpty else { return }
        var batches = [[Event]](repeating: [], count: live.count)
        for event in pollEvents() {
            if event.kind == BEACON_LOG {
                NSLog("beacon: \(event.text ?? "")")
                continue
            }
            // Not about one tab: every window's business.
            if event.tab == 0 {
                for i in batches.indices { batches[i].append(event) }
                continue
            }
            if let owner = live.firstIndex(where: { $0.owns(event.tab) }) {
                batches[owner].append(event)
            } else if event.kind == BEACON_DOWNLOAD_OFFERED {
                // Nobody to ask, and an offer nobody answers is never let go.
                beacon_download_reject(handle, UInt64(event.number))
            }
        }
        for (listener, batch) in zip(live, batches) where !batch.isEmpty {
            listener.handle(batch)
        }
    }

    /// Drain everything the browser has said since the last call. Must run on the main
    /// thread — the ABI is pulled, never pushed, precisely so this is the only thread it
    /// ever touches.
    private func pollEvents() -> [Event] {
        var out: [Event] = []
        var buffer = [BeaconEvent](repeating: BeaconEvent(), count: 64)
        while true {
            let n = buffer.withUnsafeMutableBufferPointer { beacon_poll_events(handle, $0.baseAddress, 64) }
            if n == 0 { break }
            for i in 0..<n {
                let raw = buffer[i]
                // `text` is borrowed until the next poll, so copy it now.
                let text = raw.text.map { String(cString: $0) }
                out.append(Event(kind: raw.kind, tab: raw.tab, text: text, number: raw.number))
            }
            if n < 64 { break }
        }
        return out
    }

    struct Event {
        let kind: BeaconEventKind
        let tab: BeaconTabId
        let text: String?
        let number: Double
    }

    /// Strings from the ABI are ours to free.
    private func takeString(_ pointer: UnsafeMutablePointer<CChar>?) -> String {
        guard let pointer else { return "" }
        defer { beacon_string_free(pointer) }
        return String(cString: pointer)
    }

    /// The same, keeping the ABI's distinction between "nothing to say" and an empty
    /// string. A request that never reached the network has no method; showing that as ""
    /// would put an empty column where "—" belongs.
    private func optionalString(_ pointer: UnsafeMutablePointer<CChar>?) -> String? {
        guard let pointer else { return nil }
        defer { beacon_string_free(pointer) }
        return String(cString: pointer)
    }

    /// A `BEACON_ABSENT` field as nil: the engine never reported it, which is not the same
    /// as its having been zero.
    private func present(_ value: UInt64) -> UInt64? {
        value == UInt64.max ? nil : value
    }
}
