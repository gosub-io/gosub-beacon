import AppKit
import CBeacon

/// The engine's settings, as a Settings window.
///
/// The GTK shell draws these as a `gosub://config` page because GTK can put widgets in a
/// tab. On macOS a page would be wrong twice over: settings live behind ⌘, in every Mac
/// application, and a browser page that is really a preferences panel is a thing people
/// have learned to distrust. Same store, same rules — `beacon_setting_set` decides what a
/// write means, here as there — drawn where a Mac user looks for it.
///
/// Each row gets the editor its type asks for: a switch for a boolean, a popup for a
/// setting restricted to named values, a number field for a bounded number, text for the
/// rest. Nothing is validated here; the store is asked, and a refusal puts the editor back
/// and is explained at the top. What is wrong with a `dns.*` value is shown while it is
/// typed, too.
final class SettingsWindowController: NSWindowController, NSTableViewDataSource, NSTableViewDelegate {
    private let browser: Browser
    private let table = NSTableView()
    private let searchField = NSSearchField()
    private let notice = NSTextField(labelWithString: "")
    /// Why the last edit was refused. Hidden once one is stored.
    private let refusal = NSTextField(wrappingLabelWithString: "")
    private var rows: [Browser.SettingRow] = []

    init(browser: Browser) {
        self.browser = browser
        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 720, height: 520),
            styleMask: [.titled, .closable, .miniaturizable, .resizable],
            backing: .buffered,
            defer: false
        )
        window.title = "Advanced Settings"
        window.setFrameAutosaveName("BeaconSettingsWindow")
        super.init(window: window)
        build()
        reload()
    }

    required init?(coder: NSCoder) { fatalError("not used") }

    // ── layout ────────────────────────────────────────────────────────────

    private func build() {
        guard let window else { return }
        let content = NSView()
        window.contentView = content

        searchField.placeholderString = "Search settings"
        searchField.target = self
        searchField.action = #selector(searchChanged)
        searchField.sendsSearchStringImmediately = true
        searchField.sendsWholeSearchString = false

        // Said once, at the top, rather than on the rows it applies to: which settings are
        // read at startup is the engine's business and changes, and a note that goes stale
        // is worse than one that is general.
        notice.stringValue =
            "Changes apply to the running engine. Settings read once at startup (net.*) take effect after a restart."
        notice.font = .systemFont(ofSize: 11)
        notice.textColor = .secondaryLabelColor
        notice.lineBreakMode = .byWordWrapping
        notice.maximumNumberOfLines = 2

        refusal.font = .systemFont(ofSize: 11)
        refusal.textColor = .systemRed
        refusal.isHidden = true

        let header = NSStackView(views: [notice, refusal])
        header.orientation = .vertical
        header.alignment = .leading
        header.spacing = 4

        table.dataSource = self
        table.delegate = self
        table.headerView = nil
        table.usesAlternatingRowBackgroundColors = true
        // What a row has without a note under it; one with a note is as high as it needs.
        table.rowHeight = SettingRowView.plainHeight
        table.usesAutomaticRowHeights = true
        table.style = .inset
        table.selectionHighlightStyle = .none
        let column = NSTableColumn(identifier: NSUserInterfaceItemIdentifier("setting"))
        column.resizingMask = .autoresizingMask
        table.addTableColumn(column)

        let scroller = NSScrollView()
        scroller.documentView = table
        scroller.hasVerticalScroller = true
        scroller.autohidesScrollers = true
        scroller.borderType = .noBorder

        for view in [searchField, header, scroller] as [NSView] {
            view.translatesAutoresizingMaskIntoConstraints = false
            content.addSubview(view)
        }

        NSLayoutConstraint.activate([
            searchField.topAnchor.constraint(equalTo: content.topAnchor, constant: 12),
            searchField.leadingAnchor.constraint(equalTo: content.leadingAnchor, constant: 16),
            searchField.trailingAnchor.constraint(equalTo: content.trailingAnchor, constant: -16),

            header.topAnchor.constraint(equalTo: searchField.bottomAnchor, constant: 8),
            header.leadingAnchor.constraint(equalTo: content.leadingAnchor, constant: 16),
            header.trailingAnchor.constraint(equalTo: content.trailingAnchor, constant: -16),

            scroller.topAnchor.constraint(equalTo: header.bottomAnchor, constant: 8),
            scroller.leadingAnchor.constraint(equalTo: content.leadingAnchor),
            scroller.trailingAnchor.constraint(equalTo: content.trailingAnchor),
            scroller.bottomAnchor.constraint(equalTo: content.bottomAnchor),
        ])
    }

    // ── data ──────────────────────────────────────────────────────────────

    private func reload() {
        rows = browser.settings(matching: searchField.stringValue)
        table.reloadData()
    }

    func numberOfRows(in tableView: NSTableView) -> Int { rows.count }

    func tableView(_ tableView: NSTableView, viewFor tableColumn: NSTableColumn?, row: Int) -> NSView? {
        guard row < rows.count else { return nil }
        let setting = rows[row]
        // Built fresh rather than reused: a row's editor depends on its type, and a recycled
        // switch turning up in a text setting's row is the classic table-view bug.
        let view = SettingRowView(setting: setting)
        view.problem = { [weak self] text in self?.browser.settingProblem(setting.key, text) }
        view.onCommit = { [weak self] value in
            guard let self else { return }
            let problem = self.browser.settingProblem(setting.key, value)
            self.finish(setting.key, stored: self.browser.setSetting(setting.key, to: value), problem: problem)
        }
        view.onProvider = { [weak self] provider in
            guard let self else { return }
            // A button takes no focus here, so a field may still hold typed text. Stored
            // after this, it would replace what the provider fills in.
            self.window?.makeFirstResponder(nil)
            self.finish(setting.key, stored: self.browser.useDnsProvider(provider), problem: nil)
        }
        view.onReset = { [weak self] in
            guard let self else { return }
            self.finish(setting.key, stored: self.browser.resetSetting(setting.key), problem: nil)
        }
        return view
    }

    /// After an edit: say why when it was refused, and show what the store holds.
    private func finish(_ key: String, stored: Bool, problem: String?) {
        refusal.isHidden = stored
        if !stored {
            // The store kept what it had, so the editor must go back to it rather than sit
            // there showing a value that is not in force.
            NSSound.beep()
            refusal.stringValue = "\(key) was not changed: \(problem ?? "the value is not one it takes")."
        }
        reloadPreservingScroll()
    }

    /// Rewrite the rows without throwing away where the reader was.
    ///
    /// Deferred to the next turn of the run loop on purpose: this is called from an
    /// editor's own action, and rebuilding the row that owns the control currently
    /// delivering that action — replacing a switch mid-click, or a text field while its
    /// field editor is still resigning — is how table views come apart.
    private func reloadPreservingScroll() {
        DispatchQueue.main.async { [weak self] in
            guard let self else { return }
            // By row: a note that comes or goes changes the height of the rows above.
            let top = self.table.visibleRect.origin
            let first = self.table.row(at: top)
            let offset = top.y - self.table.rect(ofRow: first).minY
            self.reload()
            guard first >= 0, first < self.rows.count else { return }
            self.table.layoutSubtreeIfNeeded()
            self.table.scroll(NSPoint(x: top.x, y: self.table.rect(ofRow: first).minY + offset))
        }
    }

    @objc private func searchChanged() {
        reload()
    }
}

/// One setting: its key, what it does, and the editor its type asks for. Under those, why
/// the setting is not used, what is wrong with a text being typed, and the DNS providers.
private final class SettingRowView: NSView {
    static let plainHeight: CGFloat = 54

    var onCommit: ((String) -> Void)?
    var onReset: (() -> Void)?
    var onProvider: ((Int) -> Void)?
    /// What is wrong with a text as the setting's value.
    var problem: ((String) -> String?)?

    private let setting: Browser.SettingRow
    private var editor: NSView?
    private let problemLabel = NSTextField(wrappingLabelWithString: "")

    init(setting: Browser.SettingRow) {
        self.setting = setting
        super.init(frame: .zero)
        build()
    }

    required init?(coder: NSCoder) { fatalError("not used") }

    private func build() {
        let key = NSTextField(labelWithString: setting.key)
        // Bold marks a setting that has been changed from its default — the one thing worth
        // being able to find by eye in a list of a hundred.
        key.font = .systemFont(ofSize: 12, weight: setting.isModified ? .semibold : .regular)

        var explanation = setting.description
        if let constraint = constraintText() {
            explanation += "  ·  \(constraint)"
        }
        explanation += "  ·  default \(setting.defaultValue.isEmpty ? "empty" : setting.defaultValue)"
        let description = NSTextField(labelWithString: explanation)
        description.font = .systemFont(ofSize: 10)
        description.textColor = .secondaryLabelColor
        description.lineBreakMode = .byTruncatingTail
        // Cut off before it makes the row wider than the table.
        description.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)

        let control = makeEditor()
        // Greyed out, not hidden: a value set for another DNS mode can still be read.
        (control as? NSControl)?.isEnabled = setting.unused == nil
        editor = control
        let notes = makeNotes()

        let reset = NSButton(
            image: NSImage(systemSymbolName: "arrow.uturn.backward", accessibilityDescription: "Reset") ?? NSImage(),
            target: self,
            action: #selector(resetClicked)
        )
        reset.isBordered = false
        reset.toolTip = "Reset to the default"
        // Nothing to undo on a setting that is already at its default.
        reset.isEnabled = setting.isModified

        for view in [key, description, control, reset, notes] as [NSView] {
            view.translatesAutoresizingMaskIntoConstraints = false
            addSubview(view)
        }

        // No higher than it has to be.
        let plain = heightAnchor.constraint(equalToConstant: Self.plainHeight)
        plain.priority = .defaultLow

        NSLayoutConstraint.activate([
            plain,
            heightAnchor.constraint(greaterThanOrEqualToConstant: Self.plainHeight),

            key.topAnchor.constraint(equalTo: topAnchor, constant: 8),
            key.leadingAnchor.constraint(equalTo: leadingAnchor, constant: 8),
            key.trailingAnchor.constraint(lessThanOrEqualTo: control.leadingAnchor, constant: -12),

            description.topAnchor.constraint(equalTo: key.bottomAnchor, constant: 2),
            description.leadingAnchor.constraint(equalTo: leadingAnchor, constant: 8),
            description.trailingAnchor.constraint(lessThanOrEqualTo: control.leadingAnchor, constant: -12),

            notes.topAnchor.constraint(equalTo: description.bottomAnchor, constant: 4),
            notes.leadingAnchor.constraint(equalTo: leadingAnchor, constant: 8),
            notes.trailingAnchor.constraint(equalTo: trailingAnchor, constant: -10),
            notes.bottomAnchor.constraint(lessThanOrEqualTo: bottomAnchor, constant: -8),

            control.centerYAnchor.constraint(equalTo: topAnchor, constant: Self.plainHeight / 2),
            control.trailingAnchor.constraint(equalTo: reset.leadingAnchor, constant: -8),
            control.widthAnchor.constraint(lessThanOrEqualToConstant: 220),

            reset.trailingAnchor.constraint(equalTo: trailingAnchor, constant: -10),
            reset.centerYAnchor.constraint(equalTo: control.centerYAnchor),
        ])
    }

    private func makeNotes() -> NSStackView {
        let notes = NSStackView()
        notes.orientation = .vertical
        notes.alignment = .leading
        notes.spacing = 3

        func add(_ label: NSTextField, _ color: NSColor) {
            label.font = .systemFont(ofSize: 10)
            label.textColor = color
            label.isSelectable = false
            notes.addArrangedSubview(label)
            label.widthAnchor.constraint(equalTo: notes.widthAnchor).isActive = true
        }

        add(problemLabel, .systemRed)
        problemLabel.isHidden = true
        if let unused = setting.unused {
            add(NSTextField(wrappingLabelWithString: unused), .labelColor)
        }

        if !setting.providers.isEmpty {
            let heading = setting.serverIsCustom ? "Provider (now a server of your own)" : "Provider"
            add(NSTextField(wrappingLabelWithString: heading), .labelColor)
        }
        for provider in setting.providers {
            let radio = NSButton(radioButtonWithTitle: provider.name, target: self, action: #selector(providerPicked(_:)))
            radio.font = .systemFont(ofSize: 12)
            radio.state = provider.isUsed ? .on : .off
            radio.tag = provider.index
            notes.addArrangedSubview(radio)

            add(NSTextField(wrappingLabelWithString: provider.about), .secondaryLabelColor)

            let policy = NSButton(title: "", target: self, action: #selector(policyClicked(_:)))
            policy.isBordered = false
            policy.attributedTitle = NSAttributedString(
                string: "Privacy policy",
                attributes: [.font: NSFont.systemFont(ofSize: 10), .foregroundColor: NSColor.linkColor]
            )
            policy.toolTip = provider.privacyPolicy
            policy.tag = provider.index
            notes.addArrangedSubview(policy)
        }
        return notes
    }

    /// The accepted values, in a form that fits on the description line.
    private func constraintText() -> String? {
        guard setting.choices.isEmpty else { return nil } // already shown by the popup
        if let (low, high) = setting.bounds {
            return "\(low)–\(high)"
        }
        return nil
    }

    private func makeEditor() -> NSView {
        // A switch is the Mac control for a boolean, and it commits the moment it moves —
        // there is nothing to confirm about a two-state value.
        if setting.type == BEACON_SETTING_BOOL {
            let toggle = NSSwitch()
            toggle.state = ["true", "1", "yes", "on"].contains(setting.value.lowercased()) ? .on : .off
            toggle.target = self
            toggle.action = #selector(switchChanged(_:))
            return toggle
        }

        // A setting restricted to named values is a popup: typing "lft" into a text field
        // and being refused is a worse way to learn what it accepts.
        if !setting.choices.isEmpty {
            let popup = NSPopUpButton()
            popup.addItems(withTitles: setting.choices)
            popup.selectItem(withTitle: setting.value)
            popup.target = self
            popup.action = #selector(popupChanged(_:))
            return popup
        }

        let field = NSTextField(string: setting.value)
        field.font = .systemFont(ofSize: 11)
        field.alignment = isNumeric ? .right : .left
        field.target = self
        field.action = #selector(fieldCommitted(_:))
        field.delegate = self
        if !isNumeric {
            // It has no width of its own, and the description would leave it a few letters.
            field.widthAnchor.constraint(equalToConstant: 220).isActive = true
        }
        if setting.unused != nil, !setting.value.isEmpty {
            // A disabled field does not scroll to the rest of a long value.
            field.toolTip = setting.value
        }
        return field
    }

    private var isNumeric: Bool {
        setting.type == BEACON_SETTING_INT || setting.type == BEACON_SETTING_UINT || setting.type == BEACON_SETTING_FLOAT
    }

    @objc private func switchChanged(_ sender: NSSwitch) {
        onCommit?(sender.state == .on ? "true" : "false")
    }

    @objc private func popupChanged(_ sender: NSPopUpButton) {
        onCommit?(sender.titleOfSelectedItem ?? setting.value)
    }

    @objc private func fieldCommitted(_ sender: NSTextField) {
        guard sender.stringValue != setting.value else { return }
        onCommit?(sender.stringValue)
    }

    @objc private func providerPicked(_ sender: NSButton) {
        // The one in use too: a server being typed over it is undone that way.
        onProvider?(sender.tag)
    }

    @objc private func policyClicked(_ sender: NSButton) {
        guard let provider = setting.providers.first(where: { $0.index == sender.tag }),
            let url = URL(string: provider.privacyPolicy)
        else { return }
        NSWorkspace.shared.open(url)
    }

    @objc private func resetClicked() {
        onReset?()
    }
}

extension SettingRowView: NSTextFieldDelegate {
    func controlTextDidChange(_ notification: Notification) {
        guard let field = notification.object as? NSTextField else { return }
        let wrong = problem?(field.stringValue)
        field.textColor = wrong == nil ? .controlTextColor : .systemRed
        problemLabel.stringValue = wrong ?? ""
        problemLabel.isHidden = wrong == nil
    }

    /// Committing on the way out as well as on Return: leaving a field with a value that
    /// was never stored is the commonest way a settings panel lies to someone.
    func controlTextDidEndEditing(_ notification: Notification) {
        guard let field = notification.object as? NSTextField else { return }
        fieldCommitted(field)
    }
}
