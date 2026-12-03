import Foundation

@main
struct PrintChecks {
    static func main() {
        let newsletter = MailMessage(
            sender: "Ana <Bell>", senderEmail: "ana@example.org", initials: "AB",
            subject: "Q3 / Q4: <Plans>", preview: "", paragraphs: ["Plans"], timeLabel: "9:41",
            toRecipients: ["you@example.org"], ccRecipients: ["team@example.org"],
            attachments: [MailAttachment(name: "budget & plan.pdf", detail: "1 MB")],
            bodyHTML: """
            <html><head><link rel="stylesheet" href="https://cdn.example.org/a.css"><script>alert(1)</script></head>
            <body><img src="https://t.example.org/open.gif" width="1"><img src="data:image/png;base64,AAAA">
            <div style="background: url(//cdn.example.org/bg.png)">Hello</div><iframe src="https://x.example.org"></iframe></body></html>
            """)
        let page = MailPrintDocument.html(for: newsletter)
        precondition(page.contains("<h1>Q3 / Q4: &lt;Plans&gt;</h1>"), "The subject is escaped")
        precondition(page.contains("<td>Ana &lt;Bell&gt; &lt;ana@example.org&gt;</td>"), "The sender is escaped")
        precondition(page.contains("<th>Cc</th><td>team@example.org</td>"))
        precondition(page.contains("<th>Attachments</th><td>budget &amp; plan.pdf</td>"), "Attachments are listed by name")
        precondition(page.contains("img-src data:;"), "The page's policy refuses network images")
        precondition(!page.contains("https://t.example.org") && !page.contains("cdn.example.org") && !page.contains("x.example.org"),
                     "Remote images, styles and frames are stripped")
        precondition(!page.contains("<script>alert"), "Scripts are stripped")
        precondition(page.contains("data:image/png;base64,AAAA"), "Embedded images stay")
        precondition(page.contains(">Hello</div>"), "The body itself stays")

        let plain = MailMessage(sender: "", senderEmail: "noreply@example.org", initials: "N", subject: "   ",
                                preview: "", paragraphs: ["Line one\nLine <two>"], timeLabel: "9:41", toRecipients: [])
        let plainPage = MailPrintDocument.html(for: plain)
        precondition(plainPage.contains("<th>From</th><td>noreply@example.org</td>"), "A bare address isn't wrapped in brackets")
        precondition(!plainPage.contains("<th>To</th>"), "An empty To row is left out")
        precondition(plainPage.contains("<p>Line one<br>Line &lt;two&gt;</p>"), "Plain text keeps its line breaks, escaped")
        precondition(MailPrintDocument.title(for: plain) == "Message")
        precondition(MailPrintDocument.suggestedFileName(for: plain) == "Message.pdf")

        precondition(MailPrintDocument.suggestedFileName(for: newsletter) == "Q3 - Q4- <Plans>.pdf",
                     "Path separators are replaced")
        var hidden = plain
        hidden.subject = "..secret\nreport"
        precondition(MailPrintDocument.suggestedFileName(for: hidden) == "secret-report.pdf", "No hidden or multi-line names")
        hidden.subject = String(repeating: "a", count: 300)
        precondition(MailPrintDocument.suggestedFileName(for: hidden).count == 124, "Long subjects are shortened")
        print("Print document checks passed")
    }
}
