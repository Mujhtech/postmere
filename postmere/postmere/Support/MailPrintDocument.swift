import Foundation
#if os(iOS)
import UIKit
#else
import AppKit
import UniformTypeIdentifiers
import WebKit
#endif

/// A message laid out for paper: who, to whom, when and the subject, then the body.
/// Remote images and styles are left out so printing never contacts the sender's
/// servers, as the reader does until images are allowed.
enum MailPrintDocument {
    static func html(for message: MailMessage) -> String {
        func escape(_ text: String) -> String {
            text.replacingOccurrences(of: "&", with: "&amp;").replacingOccurrences(of: "<", with: "&lt;")
                .replacingOccurrences(of: ">", with: "&gt;").replacingOccurrences(of: "\"", with: "&quot;")
        }
        let from = message.sender.isEmpty || message.sender == message.senderEmail ? message.senderEmail
            : message.senderEmail.isEmpty ? message.sender : "\(message.sender) <\(message.senderEmail)>"
        var rows = [("From", from)]
        if !message.toRecipients.isEmpty { rows.append(("To", message.toRecipients.joined(separator: ", "))) }
        if !message.ccRecipients.isEmpty { rows.append(("Cc", message.ccRecipients.joined(separator: ", "))) }
        rows.append(("Date", message.sentAt.formatted(date: .complete, time: .shortened)))
        if !message.attachments.isEmpty {
            rows.append(("Attachments", message.attachments.map(\.name).joined(separator: ", ")))
        }
        let header = rows.map { "<tr><th>\($0.0)</th><td>\(escape($0.1))</td></tr>" }.joined()
        let body: String
        if let html = message.receivedHTML ?? message.bodyHTML, !html.isEmpty {
            body = withoutRemoteResources(html)
        } else {
            body = message.paragraphs.map { "<p>\(escape($0).replacingOccurrences(of: "\n", with: "<br>"))</p>" }.joined()
        }
        // The envelope's selectors are specific enough that an email's own table
        // and heading rules don't restyle it. The page itself stays white: printing
        // backgrounds keeps a newsletter's coloured buttons and banners readable
        // without flooding the sheet with its outer canvas colour.
        return """
        <!doctype html><html><head><meta charset="utf-8">
        <meta http-equiv="Content-Security-Policy" content="default-src 'none'; style-src 'unsafe-inline'; img-src data:; font-src data:; form-action 'none'; base-uri 'none'">
        <meta http-equiv="x-dns-prefetch-control" content="off">
        <meta name="referrer" content="no-referrer">
        <style>
        :root { color-scheme: light only; }
        html, body { background: #fff !important; }
        body { font: 11pt -apple-system, Helvetica, sans-serif; color: #111; margin: 0; overflow-wrap: break-word; }
        #postmere-print-envelope { margin: 0 0 14pt; padding: 0 0 12pt; border-bottom: 0.5pt solid #bbb;
            font: 9.5pt -apple-system, Helvetica, sans-serif; color: #111; break-inside: avoid; }
        #postmere-print-envelope h1 { font: 600 17pt -apple-system, Helvetica, sans-serif; margin: 0 0 10pt; color: #111; }
        #postmere-print-envelope table { border-collapse: collapse; width: auto; margin: 0; }
        #postmere-print-envelope th { text-align: right; color: #666; font-weight: 500; padding: 1pt 8pt 1pt 0;
            vertical-align: top; white-space: nowrap; }
        #postmere-print-envelope td { padding: 1pt 0; }
        img, table { max-width: 100% !important; }
        img { object-fit: contain; break-inside: avoid; }
        tr { break-inside: avoid; }
        pre { white-space: pre-wrap; }
        </style></head><body>
        <header id="postmere-print-envelope">
        <h1>\(escape(message.displaySubject))</h1>
        <table>\(header)</table>
        </header>
        \(body)
        </body></html>
        """
    }

    /// Drops scripts, linked styles and anything loaded from the network.
    static func withoutRemoteResources(_ html: String) -> String {
        var result = html
        let patterns = [
            #"(?is)<script\b.*?</script>"#,
            #"(?is)<link\b[^>]*>"#,
            #"(?is)<(iframe|object|embed)\b.*?(</\1>|/?>)"#,
            #"(?i)\s(src|srcset|background)\s*=\s*("|')\s*(https?:)?//[^"']*\2"#,
            #"(?i)url\(\s*['"]?\s*(https?:)?//[^)]*\)"#,
        ]
        for pattern in patterns {
            result = result.replacingOccurrences(of: pattern, with: "", options: .regularExpression)
        }
        return result
    }

    /// The print job's name, and the PDF's title.
    static func title(for message: MailMessage) -> String {
        let subject = message.subject.trimmingCharacters(in: .whitespacesAndNewlines)
        return subject.isEmpty ? "Message" : subject
    }

    /// The subject as a file name: no path separators, no leading dot that would
    /// hide the file, and short enough for any volume.
    static func suggestedFileName(for message: MailMessage) -> String {
        let unsafe = CharacterSet(charactersIn: "/:\\").union(.newlines).union(.controlCharacters)
        let name = title(for: message).components(separatedBy: unsafe).joined(separator: "-")
            .trimmingCharacters(in: CharacterSet(charactersIn: ". ").union(.whitespaces))
        return (name.isEmpty ? "Message" : String(name.prefix(120))) + ".pdf"
    }

    #if os(iOS)
    @MainActor static func present(_ message: MailMessage) {
        let controller = UIPrintInteractionController.shared
        let info = UIPrintInfo(dictionary: nil)
        info.outputType = .general
        info.jobName = title(for: message)
        controller.printInfo = info
        let formatter = UIMarkupTextPrintFormatter(markupText: html(for: message))
        formatter.perPageContentInsets = UIEdgeInsets(top: 54, left: 54, bottom: 54, right: 54)
        controller.printFormatter = formatter
        controller.present(animated: true)
    }
    #else
    /// Opens the print panel for the message, as a sheet on the front window.
    @MainActor static func present(_ message: MailMessage) {
        guard let window = NSApp.keyWindow ?? NSApp.mainWindow else { return }
        MailPrintJob.start(message, destination: .printer, window: window)
    }

    /// Asks where to save, then writes the same pages Print… would produce.
    @MainActor static func saveAsPDF(_ message: MailMessage) {
        guard let window = NSApp.keyWindow ?? NSApp.mainWindow else { return }
        let panel = NSSavePanel()
        panel.allowedContentTypes = [.pdf]
        panel.nameFieldStringValue = suggestedFileName(for: message)
        panel.canCreateDirectories = true
        panel.beginSheetModal(for: window) { response in
            guard response == .OK, let url = panel.url else { return }
            MailPrintJob.start(message, destination: .pdf(url), window: window)
        }
    }
    #endif
}

#if os(macOS)
/// Lays the message out in an off-screen WebKit view, as the reader does, so a
/// newsletter's tables, columns and buttons keep their shape on paper. The view
/// never joins a window and lives only until its print operation reports back.
@MainActor final class MailPrintJob: NSObject, WKNavigationDelegate {
    enum Destination {
        case printer
        case pdf(URL)
    }

    private static var running: Set<MailPrintJob> = []

    private let webView: WKWebView
    private let printInfo: NSPrintInfo
    private let destination: Destination
    private let title: String
    private weak var window: NSWindow?
    private var navigation: WKNavigation?
    private var hasAllowedDocument = false
    private var isPrinting = false

    static func start(_ message: MailMessage, destination: Destination, window: NSWindow) {
        let job = MailPrintJob(title: MailPrintDocument.title(for: message), destination: destination, window: window)
        running.insert(job)
        job.navigation = job.webView.loadHTMLString(MailPrintDocument.html(for: message), baseURL: nil)
    }

    private init(title: String, destination: Destination, window: NSWindow) {
        let info = NSPrintInfo.shared.copy() as? NSPrintInfo ?? NSPrintInfo()
        info.topMargin = 36; info.bottomMargin = 36; info.leftMargin = 36; info.rightMargin = 36
        info.horizontalPagination = .fit
        info.verticalPagination = .automatic
        info.isHorizontallyCentered = false
        info.isVerticallyCentered = false
        switch destination {
        case .printer:
            info.jobDisposition = .spool
        case .pdf(let url):
            info.jobDisposition = .save
            info.dictionary()[NSPrintInfo.AttributeKey.jobSavingURL] = url
        }
        let config = WKWebViewConfiguration()
        config.websiteDataStore = .nonPersistent()
        config.defaultWebpagePreferences.allowsContentJavaScript = false
        config.preferences.shouldPrintBackgrounds = true
        let width = max(1, info.paperSize.width - info.leftMargin - info.rightMargin)
        webView = WKWebView(frame: NSRect(x: 0, y: 0, width: width, height: 800), configuration: config)
        // In Dark Mode the email's dark styles would otherwise print light text on white paper.
        webView.appearance = NSAppearance(named: .aqua)
        printInfo = info
        self.destination = destination
        self.title = title
        self.window = window
        super.init()
        webView.navigationDelegate = self
    }

    // Only the message document itself loads; a meta refresh or frame cannot replace it.
    func webView(_ webView: WKWebView, decidePolicyFor navigationAction: WKNavigationAction,
                 decisionHandler: @escaping @MainActor (WKNavigationActionPolicy) -> Void) {
        let isDocument = !hasAllowedDocument && navigationAction.request.url?.absoluteString == "about:blank"
        if isDocument { hasAllowedDocument = true }
        decisionHandler(isDocument ? .allow : .cancel)
    }

    func webView(_ webView: WKWebView, didFinish navigation: WKNavigation!) {
        guard navigation === self.navigation, !isPrinting else { return }
        guard let window else { return finish() }
        isPrinting = true
        let operation = webView.printOperation(with: printInfo)
        operation.jobTitle = title
        switch destination {
        case .printer:
            operation.printPanel.options.formUnion([.showsPaperSize, .showsOrientation, .showsScaling, .showsPreview])
        case .pdf:
            operation.showsPrintPanel = false
            operation.showsProgressPanel = false
        }
        // WebKit renders in another process, so the operation must run asynchronously:
        // a blocking run() never finishes paginating.
        operation.runModal(for: window, delegate: self,
                           didRun: #selector(printOperationDidRun(_:success:contextInfo:)), contextInfo: nil)
    }

    func webView(_ webView: WKWebView, didFail navigation: WKNavigation!, withError error: Error) {
        if navigation === self.navigation { fail() }
    }

    func webView(_ webView: WKWebView, didFailProvisionalNavigation navigation: WKNavigation!, withError error: Error) {
        if navigation === self.navigation { fail() }
    }

    func webViewWebContentProcessDidTerminate(_ webView: WKWebView) {
        if !isPrinting { fail() }
    }

    /// Without its panels, AppKit finishes the operation on a thread of its own and reports from there.
    @objc nonisolated private func printOperationDidRun(_ operation: NSPrintOperation, success: Bool,
                                                        contextInfo: UnsafeMutableRawPointer?) {
        Task { @MainActor in
            if case .pdf = self.destination, !success { return self.fail() }
            self.finish()
        }
    }

    private func fail() {
        if let window {
            let alert = NSAlert()
            if case .pdf = destination {
                alert.messageText = "The message couldn’t be saved as a PDF."
            } else {
                alert.messageText = "The message couldn’t be prepared for printing."
            }
            alert.beginSheetModal(for: window)
        }
        finish()
    }

    private func finish() {
        guard Self.running.remove(self) != nil else { return }
        webView.navigationDelegate = nil
        webView.stopLoading()
    }
}
#endif
