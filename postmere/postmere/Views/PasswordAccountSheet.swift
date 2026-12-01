import SwiftUI

/// Signs in to iCloud Mail or another IMAP server with a password. Gmail and
/// Outlook use the browser instead. The workspace server checks the IMAP and
/// SMTP sign-ins before it saves the account.
struct PasswordAccountSheet: View {
    /// "icloud" or "imap".
    let provider: String
    let session: BackendSession
    let connection: MailAccountConnection
    var reconnecting: BackendAccount? = nil
    let onSync: @MainActor @Sendable () async -> Void

    @Environment(\.dismiss) private var dismiss
    @State private var email = ""
    @State private var password = ""
    @State private var username = ""
    @State private var imapHost = ""
    @State private var imapPort = "993"
    @State private var smtpHost = ""
    @State private var smtpPort = "587"
    @State private var smtpSecurity = SMTPSecurity.starttls
    /// Hosts typed by the person stop following the email address.
    @State private var hostsEdited = false
    @State private var working = false
    @State private var error: String?

    enum SMTPSecurity: String, CaseIterable, Identifiable {
        case starttls, tls
        var id: String { rawValue }
        var title: String { self == .starttls ? "STARTTLS" : "SSL/TLS" }
        var port: String { self == .starttls ? "587" : "465" }
    }

    private var isICloud: Bool { provider == "icloud" }
    private var brand: Brand { isICloud ? .icloud : .imap }
    private var title: String {
        reconnecting != nil ? "Reconnect \(isICloud ? "iCloud" : "IMAP") account"
            : isICloud ? "Add iCloud Mail" : "Add IMAP account"
    }

    private var input: PasswordAccountInput? {
        let address = email.trimmingCharacters(in: .whitespacesAndNewlines)
        guard address.contains("@"), !password.isEmpty else { return nil }
        if isICloud {
            return PasswordAccountInput(provider: provider, email: address, password: password)
        }
        let imap = imapHost.trimmingCharacters(in: .whitespacesAndNewlines)
        let smtp = smtpHost.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !imap.isEmpty, !smtp.isEmpty,
              let imapPort = Int(imapPort), (1...65535).contains(imapPort),
              let smtpPort = Int(smtpPort), (1...65535).contains(smtpPort) else { return nil }
        let login = username.trimmingCharacters(in: .whitespacesAndNewlines)
        return PasswordAccountInput(provider: provider, email: address, password: password,
                                    username: login.isEmpty ? nil : login,
                                    imapHost: imap, imapPort: imapPort,
                                    smtpHost: smtp, smtpPort: smtpPort, smtpSecurity: smtpSecurity.rawValue)
    }

    var body: some View {
        #if os(macOS)
        VStack(alignment: .leading, spacing: 0) {
            HStack(spacing: 12) {
                BrandTile(brand: brand, size: 38)
                VStack(alignment: .leading, spacing: 2) {
                    Text(title).font(.system(size: 16, weight: .semibold))
                        .accessibilityAddTraits(.isHeader)
                    Text(isICloud ? "Uses an app-specific password" : "Any mail server with IMAP and SMTP")
                        .font(.system(size: 12)).foregroundStyle(.secondary)
                }
            }
            .padding([.horizontal, .top], 20)
            form.formStyle(.grouped).scrollBounceBehavior(.basedOnSize)
            HStack {
                if working { ProgressView().controlSize(.small) }
                Spacer()
                Button("Cancel") { dismiss() }.keyboardShortcut(.cancelAction)
                Button(reconnecting == nil ? "Add Account" : "Reconnect", action: submit)
                    .keyboardShortcut(.defaultAction)
                    .buttonStyle(.borderedProminent)
                    .disabled(input == nil || working)
            }
            .padding([.horizontal, .bottom], 20)
        }
        .frame(width: 460)
        .frame(minHeight: isICloud ? 330 : 560)
        .onAppear(perform: prefill)
        #else
        NavigationStack {
            form
                .navigationTitle(title)
                .navigationBarTitleDisplayMode(.inline)
                .toolbar {
                    ToolbarItem(placement: .cancellationAction) { Button("Cancel") { dismiss() } }
                    ToolbarItem(placement: .confirmationAction) {
                        if working { ProgressView() } else {
                            Button(reconnecting == nil ? "Add" : "Reconnect", action: submit).disabled(input == nil)
                        }
                    }
                }
        }
        .onAppear(perform: prefill)
        #endif
    }

    private var form: some View {
        Form {
            Section {
                TextField("Email", text: $email, prompt: Text(isICloud ? "name@icloud.com" : "name@example.com"))
                    .textContentType(.username)
                    .autocorrectionDisabled()
                    .disabled(reconnecting != nil)
                    #if os(iOS)
                    .keyboardType(.emailAddress)
                    .textInputAutocapitalization(.never)
                    #endif
                    .onChange(of: email) { _, value in followAddress(value) }
                SecureField(isICloud ? "App-specific password" : "Password", text: $password)
                    .textContentType(.password)
            } footer: {
                if isICloud {
                    VStack(alignment: .leading, spacing: 4) {
                        Text("iCloud needs an app-specific password, not your Apple Account password. Create one under Sign-In and Security → App-Specific Passwords.")
                        Link("Create an app-specific password", destination: URL(string: "https://account.apple.com/account/manage")!)
                    }
                    .font(.footnote)
                }
            }
            if !isICloud {
                Section("Incoming mail (IMAP)") {
                    hostField("Server", text: $imapHost, prompt: "imap.example.com")
                    portField(text: $imapPort)
                    TextField("User name", text: $username, prompt: Text("Same as email"))
                        .textContentType(.username)
                        .autocorrectionDisabled()
                        #if os(iOS)
                        .textInputAutocapitalization(.never)
                        #endif
                }
                Section {
                    hostField("Server", text: $smtpHost, prompt: "smtp.example.com")
                    Picker("Security", selection: $smtpSecurity) {
                        ForEach(SMTPSecurity.allCases) { Text($0.title).tag($0) }
                    }
                    .onChange(of: smtpSecurity) { old, new in
                        if smtpPort == old.port { smtpPort = new.port }
                    }
                    portField(text: $smtpPort)
                } header: {
                    Text("Outgoing mail (SMTP)")
                } footer: {
                    Text("Postmere always connects securely. IMAP uses SSL/TLS; servers that only offer unencrypted connections can't be added.")
                        .font(.footnote)
                }
            }
            if let error {
                Section {
                    Label(error, systemImage: "exclamationmark.circle")
                        .foregroundStyle(.red)
                        .font(.callout)
                        .textSelection(.enabled)
                }
            }
        }
        .disabled(working)
    }

    private func hostField(_ label: String, text: Binding<String>, prompt: String) -> some View {
        TextField(label, text: Binding(get: { text.wrappedValue }, set: { text.wrappedValue = $0; hostsEdited = true }),
                  prompt: Text(prompt))
            .textContentType(.URL)
            .autocorrectionDisabled()
            #if os(iOS)
            .keyboardType(.URL)
            .textInputAutocapitalization(.never)
            #endif
    }

    private func portField(text: Binding<String>) -> some View {
        TextField("Port", text: text)
            #if os(iOS)
            .keyboardType(.numberPad)
            #endif
    }

    private func prefill() {
        guard let reconnecting, email.isEmpty else { return }
        email = reconnecting.email
    }

    /// Guess imap.example.com and smtp.example.com until the person edits them.
    private func followAddress(_ value: String) {
        guard !isICloud, !hostsEdited else { return }
        let domain = value.split(separator: "@").last.map(String.init)?.lowercased() ?? ""
        let guess = value.contains("@") && domain.contains(".")
        imapHost = guess ? "imap.\(domain)" : ""
        smtpHost = guess ? "smtp.\(domain)" : ""
    }

    private func submit() {
        guard let input, !working else { return }
        working = true
        error = nil
        Task {
            defer { working = false }
            do {
                try await connection.connectWithPassword(input, session: session, reconnecting: reconnecting, onSync: onSync)
                password = ""
                dismiss()
            } catch {
                self.error = error.localizedDescription
            }
        }
    }
}
