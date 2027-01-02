import AppKit
import CBeacon

/// The question before a name goes to the system's DNS, as a strip above the page. Not a
/// sheet: it is about the whole browser and not one tab, and browsing goes on under it.
///
/// Says what the browser says. Hidden when no question is out.
final class DnsQuestionStrip: NSView {
    /// The question was answered, or the answer not taken: read it again.
    var onAnswered: (() -> Void)?

    private let browser: Browser
    /// The id of the question drawn, so an answer is for what was read.
    private var question: UInt64 = 0
    private var isWarning = false

    private let icon = NSImageView()
    private let heading = NSTextField(wrappingLabelWithString: "")
    private let text = NSTextField(wrappingLabelWithString: "")

    init(browser: Browser) {
        self.browser = browser
        super.init(frame: .zero)
        isHidden = true
        build()
    }

    required init?(coder: NSCoder) { fatalError("not used") }

    private func build() {
        wantsLayer = true
        clipsToBounds = true

        icon.image = NSImage(systemSymbolName: "exclamationmark.triangle.fill", accessibilityDescription: "Warning")
        icon.contentTintColor = .systemOrange
        icon.setContentHuggingPriority(.required, for: .horizontal)

        heading.font = .systemFont(ofSize: NSFont.systemFontSize, weight: .semibold)
        text.font = .systemFont(ofSize: NSFont.smallSystemFontSize)
        for label in [heading, text] {
            // A click in it must not take the focus from the page.
            label.isSelectable = false
            // Wraps in the window's width instead of widening the window.
            label.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
            label.setContentHuggingPriority(.defaultLow, for: .horizontal)
        }

        let closeLabel = browser.dnsChoiceLabel(BEACON_DNS_CLOSE)
        let close = NSButton(
            image: NSImage(systemSymbolName: "xmark", accessibilityDescription: closeLabel) ?? NSImage(),
            target: self,
            action: #selector(closeClicked)
        )
        close.isBordered = false
        close.toolTip = closeLabel
        close.setContentHuggingPriority(.required, for: .horizontal)

        let top = NSStackView(views: [icon, heading, close])
        top.alignment = .firstBaseline
        // The heading takes what the others leave, which puts the close button at the edge.
        top.distribution = .fill
        top.spacing = 8

        let buttons = NSStackView(views: [
            NSButton(title: browser.dnsChoiceLabel(BEACON_DNS_DENY), target: self, action: #selector(denyClicked)),
            NSButton(title: browser.dnsChoiceLabel(BEACON_DNS_ALLOW_NAME), target: self, action: #selector(allowNameClicked)),
            NSButton(title: browser.dnsChoiceLabel(BEACON_DNS_ALLOW_ALL), target: self, action: #selector(allowAllClicked)),
        ])
        buttons.spacing = 6
        // Not stretched to the strip's width, so they end up at its right.
        buttons.setHuggingPriority(.required, for: .horizontal)

        let rows = NSStackView(views: [top, text, buttons])
        rows.orientation = .vertical
        rows.alignment = .trailing
        rows.spacing = 4
        rows.translatesAutoresizingMaskIntoConstraints = false
        addSubview(rows)

        NSLayoutConstraint.activate([
            rows.topAnchor.constraint(equalTo: topAnchor, constant: 8),
            rows.leadingAnchor.constraint(equalTo: leadingAnchor, constant: 12),
            rows.trailingAnchor.constraint(equalTo: trailingAnchor, constant: -12),
            rows.bottomAnchor.constraint(equalTo: bottomAnchor, constant: -8),
            top.widthAnchor.constraint(equalTo: rows.widthAnchor),
            text.widthAnchor.constraint(equalTo: rows.widthAnchor),
        ])
    }

    /// Draw the question the browser has out, or hide.
    func refresh() {
        guard let out = browser.dnsQuestion else {
            question = 0
            isHidden = true
            return
        }
        question = out.id
        heading.stringValue = out.heading
        text.stringValue = out.text
        isWarning = out.isWarning
        icon.isHidden = !out.isWarning
        needsDisplay = true
        isHidden = false
    }

    override func draw(_ dirtyRect: NSRect) {
        NSColor.windowBackgroundColor.setFill()
        // Clipped to the view: a dirty rect can be larger than the view it belongs to.
        dirtyRect.intersection(bounds).fill()
        (isWarning ? NSColor.systemOrange.withAlphaComponent(0.18) : NSColor.labelColor.withAlphaComponent(0.04)).setFill()
        dirtyRect.intersection(bounds).fill(using: .sourceOver)
        (isWarning ? NSColor.systemOrange : NSColor.separatorColor).setFill()
        NSRect(x: 0, y: 0, width: bounds.width, height: 1).intersection(dirtyRect).fill(using: .sourceOver)
    }

    @objc private func closeClicked() { answer(BEACON_DNS_CLOSE) }
    @objc private func denyClicked() { answer(BEACON_DNS_DENY) }
    @objc private func allowNameClicked() { answer(BEACON_DNS_ALLOW_NAME) }
    @objc private func allowAllClicked() { answer(BEACON_DNS_ALLOW_ALL) }

    private func answer(_ choice: BeaconDnsChoice) {
        browser.answerDnsQuestion(question, choice)
        onAnswered?()
    }
}
