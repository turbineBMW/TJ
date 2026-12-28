import SwiftUI
import TJCore
import VisionKit

struct ComputersView: View {
    @Environment(Store.self) private var store
    @State private var forgetting: String?

    var body: some View {
        List {
            ForEach(store.hosts, id: \.address) { host in
                Section {
                    LabeledContent("Status") { Pill(host.problem ?? "Connected", host.online ? .good : .bad) }
                    LabeledContent("Address", value: host.address)
                    if let last = host.last { LabeledContent("Last contact", value: last.ago) }
                    Button("Forget this computer", role: .destructive) { forgetting = host.address }
                        .confirmationDialog("Forget \(host.name)?", isPresented: Binding { forgetting == host.address } set: { if !$0 { forgetting = nil } }) {
                            Button("Forget", role: .destructive) { Task { await store.forget(host.address) } }
                        } message: {
                            Text("This removes the key and saved conversations from the phone. To stop the key from working, also run tj revoke on the computer.")
                        }
                } header: {
                    Text(host.name)
                }
            }
        }
        .overlay {
            if store.hosts.isEmpty {
                ContentUnavailableView {
                    Label("No computers", systemImage: "desktopcomputer")
                } actions: {
                    Button("Pair a computer") { store.showsPairing = true }.buttonStyle(.glassProminent)
                }
            }
        }
        .navigationTitle("Computers")
        .refreshable { await store.refreshAll() }
        .toolbar { Button("Pair a computer", systemImage: "plus") { store.showsPairing = true } }
    }
}

struct PairView: View {
    @Environment(Store.self) private var store
    @Environment(\.dismiss) private var dismiss
    @State private var address: String
    @State private var code: String
    @State private var scanning = false
    @State private var working = false
    @State private var failure: String?

    init(link: PairLink?) {
        _address = State(initialValue: link?.address ?? "")
        _code = State(initialValue: link?.code ?? "")
    }

    var body: some View {
        NavigationStack {
            Form {
                Section {
                    if DataScannerViewController.isSupported {
                        Button("Scan QR code", systemImage: "qrcode.viewfinder") { scanning = true }
                    }
                } footer: {
                    Text("In TJ on the computer, open Settings, General, and start pairing. The code lasts 30 seconds.")
                }
                Section("Or type it") {
                    TextField("laptop.example.ts.net:8443", text: $address)
                        .keyboardType(.URL)
                        .textInputAutocapitalization(.never)
                        .autocorrectionDisabled()
                    TextField("Six-digit code", text: $code).keyboardType(.numberPad).monospacedDigit()
                }
                if let failure { Text(failure).foregroundStyle(.red) }
            }
            .navigationTitle("Pair a computer")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) { Button("Cancel", role: .cancel) { dismiss() } }
                ToolbarItem(placement: .confirmationAction) {
                    if working { ProgressView() } else { Button("Pair", role: .confirm, action: pair).disabled(code.count != 6 || address.isEmpty) }
                }
            }
            .fullScreenCover(isPresented: $scanning) {
                ScannerScreen { link in
                    (address, code, scanning) = (link.address, link.code, false)
                    pair()
                }
            }
        }
        .interactiveDismissDisabled(working)
    }

    private func pair() {
        (working, failure) = (true, nil)
        Task {
            defer { working = false }
            do {
                try await store.pair(address: PairLink.address(address), code: code)
                dismiss()
            } catch is CancellationError {
            } catch {
                failure = error.localizedDescription
            }
        }
    }
}

private struct ScannerScreen: View {
    @Environment(\.dismiss) private var dismiss
    let found: (PairLink) -> Void

    var body: some View {
        Scanner(found: found)
            .ignoresSafeArea()
            .overlay(alignment: .bottom) {
                Button("Cancel") { dismiss() }.buttonStyle(.glass).controlSize(.large).padding()
            }
    }
}

private struct Scanner: UIViewControllerRepresentable {
    let found: (PairLink) -> Void

    func makeCoordinator() -> Coordinator { Coordinator(found) }
    func makeUIViewController(context: Context) -> DataScannerViewController {
        let scanner = DataScannerViewController(recognizedDataTypes: [.barcode(symbologies: [.qr])], isHighlightingEnabled: true)
        scanner.delegate = context.coordinator
        return scanner
    }
    func updateUIViewController(_ scanner: DataScannerViewController, context: Context) {
        if !scanner.isScanning { try? scanner.startScanning() }
    }
    static func dismantleUIViewController(_ scanner: DataScannerViewController, coordinator: Coordinator) { scanner.stopScanning() }

    final class Coordinator: DataScannerViewControllerDelegate {
        let found: (PairLink) -> Void
        private var done = false
        init(_ found: @escaping (PairLink) -> Void) { self.found = found }

        func dataScanner(_ scanner: DataScannerViewController, didAdd items: [RecognizedItem], allItems: [RecognizedItem]) {
            for case .barcode(let code) in items {
                guard !done, let link = code.payloadStringValue.flatMap(URL.init(string:)).flatMap(PairLink.init) else { continue }
                done = true
                found(link)
            }
        }
    }
}
